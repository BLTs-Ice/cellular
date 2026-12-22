//! Sample phone CPU, memory and battery counters without starting a modem.
//!
//! Use `idle 60 5` for passive measurement. The optional `usb 30 5` control
//! writes 1 MiB/s of zeros to a pipe (normally USB SSH stdout), and JSON
//! to stderr. The caller chooses the transport. No sockets are opened here.
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Map, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{self, Write},
    os::{
        fd::AsFd,
        unix::fs::{FileTypeExt, MetadataExt},
    },
    path::{Path, PathBuf},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

const GROUPS: [&str; 4] = ["quickshell", "labwc", "cellular", "network"];
const POWER: [&str; 6] = [
    "power_now",
    "current_now",
    "voltage_now",
    "capacity",
    "temp",
    "energy_now",
];

fn unit(group: &str) -> Option<&'static str> {
    match group {
        "cellular" => Some("cellular.service"),
        "network" => Some("NetworkManager.service"),
        _ => None,
    }
}

fn read(path: impl AsRef<Path>) -> String {
    fs::read_to_string(path).map_or_else(|_| String::new(), |s| s.trim().to_owned())
}

fn number(path: impl AsRef<Path>) -> Option<i64> {
    read(path).parse().ok()
}

fn pairs(path: impl AsRef<Path>) -> BTreeMap<String, i64> {
    read(path)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let key = fields.next()?.trim_end_matches(':').to_owned();
            Some((key, fields.next()?.parse().ok()?))
        })
        .collect()
}

fn round(value: f64, digits: i32) -> f64 {
    let scale = 10f64.powi(digits);
    (value * scale).round() / scale
}

/// Distinguishes restarted services and reused PIDs. Never reported.
#[derive(Clone, Debug, PartialEq)]
enum Owner {
    Absent,
    Cgroup(u64),
    Tasks(Vec<(String, String)>),
}

#[derive(Clone, Debug)]
struct Group {
    n: usize,
    rss: Option<i64>,
    pss: Option<i64>,
    /// Absent for desktop processes and missing services.
    charged: Option<Option<i64>>,
    us: Option<f64>,
    owner: Owner,
}

struct Snapshot {
    time: Instant,
    total: i64,
    busy: i64,
    reader_us: f64,
    /// Values reported unchanged.
    row: Map<String, Value>,
    groups: BTreeMap<&'static str, Group>,
}

type Desktop = BTreeMap<String, Vec<String>>;

struct Meter {
    proc: PathBuf,
    sys: PathBuf,
    page_kib: i64,
    clock: f64,
}

fn cgroup_pids(folder: &Path, pids: &mut BTreeSet<String>) {
    pids.extend(
        read(folder.join("cgroup.procs"))
            .split_whitespace()
            .map(str::to_owned),
    );
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            cgroup_pids(&entry.path(), pids);
        }
    }
}

fn reader_us() -> f64 {
    let mut t = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: t is a valid timespec for the duration of the call.
    unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut t) };
    t.tv_sec as f64 * 1e6 + t.tv_nsec as f64 / 1e3
}

impl Meter {
    fn phone() -> Self {
        // SAFETY: sysconf takes no pointers.
        let (page, clock) = unsafe {
            (
                libc::sysconf(libc::_SC_PAGESIZE),
                libc::sysconf(libc::_SC_CLK_TCK),
            )
        };
        Self {
            proc: "/proc".into(),
            sys: "/sys".into(),
            page_kib: page as i64 / 1024,
            clock: clock as f64,
        }
    }

    /// Cache singleton desktop PIDs. Always rescan service subgroups for workers.
    fn members(&self, group: &str, desktop: &mut Desktop) -> Vec<String> {
        let named = |pid: &str| read(self.proc.join(pid).join("comm")) == group;
        if let Some(pids) = desktop.get(group) {
            if !pids.is_empty() && pids.iter().all(|pid| named(pid)) {
                return pids.clone();
            }
        }
        let pids: Vec<_> = fs::read_dir(&self.proc)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.bytes().all(|b| b.is_ascii_digit()) && named(name))
            .collect();
        desktop.insert(group.to_owned(), pids.clone());
        pids
    }

    fn collect(&self, group: &str, desktop: &mut Desktop) -> Group {
        let mut state = Group {
            n: 0,
            rss: None,
            pss: None,
            charged: None,
            us: None,
            owner: Owner::Absent,
        };
        let pids = if let Some(unit) = unit(group) {
            let folder = self.sys.join("fs/cgroup/system.slice").join(unit);
            let mut pids = BTreeSet::new();
            if let Ok(info) = fs::metadata(&folder) {
                cgroup_pids(&folder, &mut pids);
                state.us = pairs(folder.join("cpu.stat"))
                    .get("usage_usec")
                    .map(|&v| v as f64);
                state.charged = Some(number(folder.join("memory.current")));
                state.owner = Owner::Cgroup(info.ino());
            }
            pids.into_iter().collect()
        } else {
            self.members(group, desktop)
        };
        let (mut rss, mut pss, mut ticks) = (0, Some(0), 0);
        let mut ids = Vec::new();
        for pid in pids {
            let root = self.proc.join(&pid);
            let stat = read(root.join("stat"));
            // Linux allows spaces and closing parentheses in comm. Split at the last one.
            let Some((_, tail)) = stat.rsplit_once(") ") else {
                continue;
            };
            let fields: Vec<_> = tail.split_whitespace().collect();
            if fields.len() < 22 {
                continue;
            }
            let value = |i: usize| fields[i].parse::<i64>().unwrap_or(0);
            ticks += value(11) + value(12);
            let detail = pairs(root.join("smaps_rollup"));
            rss += detail
                .get("Rss")
                .copied()
                .unwrap_or(value(21) * self.page_kib);
            pss = pss.and_then(|sum| Some(sum + detail.get("Pss")?));
            ids.push((pid, fields[19].to_owned()));
        }
        state.n = ids.len();
        if !ids.is_empty() {
            (state.rss, state.pss) = (Some(rss), pss);
        }
        if unit(group).is_none() {
            state.us = Some(ticks as f64 * 1e6 / self.clock);
            state.owner = Owner::Tasks(ids);
        }
        state
    }

    fn sample(&self, desktop: &mut Desktop) -> Result<Snapshot> {
        let stat = read(self.proc.join("stat"));
        // The guest counters already contribute to user and nice.
        let ticks = stat
            .lines()
            .next()
            .unwrap_or("")
            .split_whitespace()
            .skip(1)
            .take(8)
            .map(str::parse::<i64>)
            .collect::<Result<Vec<_>, _>>()?;
        ensure!(ticks.len() == 8, "Unexpected CPU counters");
        let mem = pairs(self.proc.join("meminfo"));
        let mem = |key: &str| {
            mem.get(key)
                .copied()
                .with_context(|| format!("Missing {key}"))
        };
        let supply = self.sys.join("class/power_supply");
        let battery = supply.join("macsmc-battery");
        let power: Map<_, _> = POWER
            .iter()
            .map(|k| ((*k).to_owned(), json!(number(battery.join(k)))))
            .collect();
        let light = fs::read_dir(self.sys.join("class/backlight"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path().join("actual_brightness"))
            .find(|p| p.exists())
            .and_then(number);
        let row = json!({
            "ram": mem("MemTotal")? - mem("MemAvailable")?,
            "slab": mem("SUnreclaim")?,
            "power": power,
            "ac": number(supply.join("macsmc-ac/online")),
            "battery": read(battery.join("status")),
            "light": light,
            "wifi": read(self.sys.join("class/net/wld0/operstate")),
            "online": read(self.sys.join("devices/system/cpu/online")),
        });
        let Value::Object(row) = row else {
            unreachable!()
        };
        let total: i64 = ticks.iter().sum();
        Ok(Snapshot {
            time: Instant::now(),
            total,
            busy: total - ticks[3] - ticks[4],
            reader_us: reader_us(),
            row,
            groups: GROUPS
                .iter()
                .map(|&g| (g, self.collect(g, desktop)))
                .collect(),
        })
    }

    fn measure(&self, seconds: u64, interval: u64, out: &mut dyn Write) -> Result<()> {
        let start = Instant::now();
        let mut previous = None;
        let mut desktop = Desktop::new();
        for offset in (0..=seconds).step_by(interval as usize) {
            pause_until(start + Duration::from_secs(offset));
            let current = self.sample(&mut desktop)?;
            writeln!(out, "{}", interval_row(&current, previous.as_ref(), start))?;
            out.flush()?;
            previous = Some(current);
        }
        Ok(())
    }

    fn usb_control(
        &self,
        seconds: u64,
        interval: u64,
        mut pipe: File,
        report: &mut dyn Write,
    ) -> Result<()> {
        let kind = pipe.metadata()?.file_type();
        ensure!(
            kind.is_fifo() || kind.is_socket(),
            "The USB control needs a pipe or an SSH channel on stdout."
        );
        let (done, finished) = mpsc::channel();
        thread::spawn(move || {
            let payload = [0; 65536];
            let start = Instant::now();
            let result = (0..16 * seconds).try_for_each(|i| {
                pause_until(start + Duration::from_millis(i * 1000 / 16));
                pipe.write_all(&payload)
            });
            let _ = done.send(result);
        });
        self.measure(seconds, interval, report)?;
        finished
            .recv_timeout(Duration::from_secs(3))
            .context("USB transfer incomplete.")?
            .context("USB transfer failed.")
    }
}

fn pause_until(time: Instant) {
    thread::sleep(time.saturating_duration_since(Instant::now()));
}

fn cpu_percent(prior: &Group, state: &Group, elapsed: f64) -> Option<f64> {
    if state.n == 0 || prior.n == 0 || prior.owner != state.owner || elapsed <= 0. {
        return None;
    }
    let used = state.us? - prior.us?;
    (used >= 0.).then(|| round(used / elapsed / 1e4, 5))
}

/// Never emit PIDs, inode numbers, start ticks or other process metadata.
fn interval_row(current: &Snapshot, prior: Option<&Snapshot>, start: Instant) -> Value {
    let mut row = current.row.clone();
    let seconds = current.time.saturating_duration_since(start).as_secs_f64();
    row.insert("seconds".into(), json!(round(seconds, 4)));
    let elapsed = prior.map(|p| current.time.saturating_duration_since(p.time).as_secs_f64());
    if let (Some(prior), Some(elapsed)) = (prior, elapsed) {
        let (total, busy) = (current.total - prior.total, current.busy - prior.busy);
        let cpu = (total > 0 && (0..=total).contains(&busy))
            .then(|| round(100. * busy as f64 / total as f64, 4));
        row.insert("cpu".into(), json!(cpu));
        let reader = (current.reader_us - prior.reader_us) / elapsed / 1e4;
        row.insert("sampler".into(), json!(round(reader, 4)));
    }
    for (&name, state) in &current.groups {
        let mut group = json!({"n": state.n, "rss": state.rss, "pss": state.pss});
        if let Some(charged) = state.charged {
            group["charged"] = json!(charged);
        }
        if let (Some(prior), Some(elapsed)) = (prior, elapsed) {
            if let Some(cpu) = cpu_percent(&prior.groups[name], state, elapsed) {
                group["cpu"] = json!(cpu);
            }
        }
        row.insert(name.into(), group);
    }
    row.into()
}

fn limits(seconds: &str, interval: &str) -> Result<(u64, u64)> {
    match (seconds.parse(), interval.parse()) {
        (Ok(s), Ok(i)) if 1 <= i && i <= s && s <= 300 && s % i == 0 => Ok((s, i)),
        _ => bail!("Use 1 to 300 seconds and a positive interval that divides the duration."),
    }
}

pub fn run(mode: &str, seconds: &str, interval: &str) -> Result<()> {
    let (seconds, interval) = limits(seconds, interval)?;
    let meter = Meter::phone();
    match mode {
        "idle" => meter.measure(seconds, interval, &mut io::stdout()),
        "usb" => {
            let pipe = File::from(io::stdout().as_fd().try_clone_to_owned()?);
            meter.usb_control(seconds, interval, pipe, &mut io::stderr())
        }
        _ => bail!("Choose idle or usb."),
    }
}

#[cfg(test)]
mod tests {
    //! Offline process and cgroup fixtures for the resource sampler.
    use super::*;
    use std::io::Read;

    struct Fixture {
        _tmp: tempfile::TempDir,
        meter: Meter,
    }

    fn write(path: PathBuf, value: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, value).unwrap();
    }

    impl Fixture {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let (proc, sys) = (tmp.path().join("proc"), tmp.path().join("sys"));
            write(
                proc.join("meminfo"),
                "MemTotal: 2048 kB\nMemAvailable: 512 kB\nSUnreclaim: 9 kB",
            );
            write(proc.join("stat"), "cpu 30 0 5 45 10 5 4 1 20 2\n");
            write(sys.join("devices/system/cpu/online"), "0-5");
            Self {
                _tmp: tmp,
                meter: Meter {
                    proc,
                    sys,
                    page_kib: 16,
                    clock: 100.,
                },
            }
        }
        fn task(&self, pid: u32, name: &str, start: u32, pss: Option<u32>) {
            let folder = self.meter.proc.join(pid.to_string());
            let mut fields = vec!["0".to_owned(); 22];
            fields[0] = "S".into();
            (fields[11], fields[12]) = ("10".into(), "5".into());
            (fields[19], fields[21]) = (start.to_string(), "3".into());
            write(folder.join("comm"), name);
            write(
                folder.join("stat"),
                &format!("{pid} (task name ) with spaces) {}", fields.join(" ")),
            );
            if let Some(pss) = pss {
                write(
                    folder.join("smaps_rollup"),
                    &format!("Rss: 96 kB\nPss: {pss} kB\n"),
                );
            }
        }
        fn sample(&self) -> Snapshot {
            self.meter.sample(&mut Desktop::new()).unwrap()
        }
    }

    #[test]
    fn absent_service_and_first_sample() {
        let snap = Fixture::new().sample();
        assert_eq!((snap.total, snap.busy), (100, 45));
        let row = interval_row(&snap, None, snap.time);
        assert_eq!(row["ram"], 1536);
        assert_eq!(row["online"], "0-5");
        assert!(row["power"].as_object().unwrap()["current_now"].is_null());
        assert!(row.get("cpu").is_none());
        assert_eq!(row["cellular"], json!({"n": 0, "rss": null, "pss": null}));
    }

    #[test]
    fn no_process_metadata_in_report() {
        let f = Fixture::new();
        f.task(987654, "labwc", 424242, Some(55));
        let snap = f.sample();
        assert_eq!(snap.groups["labwc"].us, Some(150000.));
        let row = interval_row(&snap, None, snap.time);
        assert_eq!(row["labwc"], json!({"n": 1, "rss": 96, "pss": 55}));
        let text = row.to_string();
        assert!(!text.contains("987654") && !text.contains("424242"));
    }

    #[test]
    fn cgroup_includes_workers_and_hidden_pss_is_unknown() {
        let f = Fixture::new();
        let folder = f.meter.sys.join("fs/cgroup/system.slice/cellular.service");
        write(folder.join("cpu.stat"), "usage_usec 50123\nuser_usec 12");
        write(folder.join("cgroup.procs"), "76\n");
        write(folder.join("child/cgroup.procs"), "77\n");
        f.task(76, "main", 1, Some(25));
        f.task(77, "worker", 1, None);
        let state = f.meter.collect("cellular", &mut Desktop::new());
        assert_eq!((state.n, state.rss, state.pss), (2, Some(144), None));
        assert_eq!(state.us, Some(50123.));
    }

    #[test]
    fn service_cpu_does_not_span_a_reset_or_restart() {
        let start = Group {
            n: 1,
            rss: None,
            pss: None,
            charged: None,
            us: Some(300000.),
            owner: Owner::Cgroup(7),
        };
        let end = Group {
            us: Some(330000.),
            ..start.clone()
        };
        assert_eq!(cpu_percent(&start, &end, 3.), Some(1.));
        for state in [
            Group {
                owner: Owner::Cgroup(9),
                ..end.clone()
            },
            Group {
                us: Some(0.),
                ..end.clone()
            },
            Group {
                us: None,
                ..end.clone()
            },
            Group {
                n: 0,
                ..end.clone()
            },
        ] {
            assert_eq!(cpu_percent(&start, &state, 3.), None);
        }
    }

    #[test]
    fn same_pid_new_task() {
        let f = Fixture::new();
        let mut desktop = Desktop::new();
        f.task(751, "quickshell", 100, None);
        let start = f.meter.collect("quickshell", &mut desktop);
        f.task(751, "quickshell", 900, None);
        let end = f.meter.collect("quickshell", &mut desktop);
        assert_eq!((start.n, end.n), (1, 1));
        assert_eq!(cpu_percent(&start, &end, 2.), None);
    }

    #[test]
    fn invalid_limits_are_rejected() {
        for (seconds, interval) in [("1", "0"), ("301", "1"), ("5", "2"), ("x", "1")] {
            assert!(limits(seconds, interval).is_err());
        }
        assert_eq!(limits("60", "5").unwrap(), (60, 5));
    }

    #[test]
    fn usb_sends_a_bounded_control_buffer() -> Result<()> {
        let f = Fixture::new();
        let (mut reader, writer) = io::pipe()?;
        let received = thread::spawn(move || {
            let mut data = Vec::new();
            reader.read_to_end(&mut data).map(|_| data)
        });
        let mut report = Vec::new();
        let pipe = File::from(std::os::fd::OwnedFd::from(writer));
        f.meter.usb_control(1, 1, pipe, &mut report)?;
        assert!(received.join().unwrap()? == vec![0; 1024 * 1024]);
        let rows = String::from_utf8(report)?
            .lines()
            .map(serde_json::from_str)
            .collect::<Result<Vec<Value>, _>>()?;
        assert_eq!(rows.len(), 2);
        assert!(rows[0].get("cpu").is_none() && rows[1].get("cpu").is_some());
        let file = File::open(f.meter.proc.join("stat"))?;
        assert!(f.meter.usb_control(1, 1, file, &mut Vec::new()).is_err());
        Ok(())
    }
}
