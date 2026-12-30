//! Notifications rwm raises itself: network links, the power cord, the
//! battery and finished file copies. Everything is read from `/sys` and
//! `/proc`, so nothing here needs another daemon.

use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use super::store::{Request, Urgency};

/// Copies shorter than this may go unnoticed.
const TICK: Duration = Duration::from_secs(1);
/// Samples a link must hold a new state: roaming drops it for a moment.
const LINK_SAMPLES: u32 = 3;
const LOW_BATTERY: u32 = 20;
const EMPTY_BATTERY: u32 = 10;

// Fixed ids, so a newer event replaces the card of the older one.
const POWER_ID: u32 = u32::MAX - 1;
const BATTERY_ID: u32 = u32::MAX - 2;
const NETWORK_ID: u32 = u32::MAX - 100;

/// Smaller files copy too fast to be worth a notification.
const MIN_COPY: u64 = 1 << 20;
/// How far the read and write positions of one copy may be apart.
const COPY_SLACK: u64 = 64 << 20;
/// Samples without an open copy before the job counts as over, so that the
/// gap between two files does not end it.
const QUIET_SAMPLES: u32 = 2;
/// Programs watched for copies; `RWM_COPY_PROGRAMS=a,b` adds more.
const COPY_PROGRAMS: [&str; 14] = [
    "cp",
    "mv",
    "rsync",
    "dd",
    "scp",
    "pcmanfm",
    "pcmanfm-qt",
    "thunar",
    "nautilus",
    "nemo",
    "dolphin",
    "rustfm",
    "folnix",
    "vexfm",
];

fn event(id: u32, glyph: char, summary: &str, body: String) -> Request {
    Request {
        app_name: "rwm".into(),
        replaces_id: id,
        summary: summary.into(),
        body,
        glyph: Some(glyph),
        timeout: -1,
        ..Request::default()
    }
}

fn read(path: &Path) -> String {
    fs::read_to_string(path)
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

fn entries(dir: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = fs::read_dir(dir)
        .map(|d| d.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    found.sort();
    found
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Power {
    /// `None` when the machine reports no mains adapter.
    plugged: Option<bool>,
    percent: Option<u32>,
    full: bool,
}

fn read_power(sys: &Path) -> Power {
    let mut power = Power::default();
    for supply in entries(&sys.join("class/power_supply")) {
        match read(&supply.join("type")).as_str() {
            "Mains" => {
                let online = read(&supply.join("online")) == "1";
                power.plugged = Some(power.plugged == Some(true) || online);
            }
            // Mice and headsets report their own batteries with this scope.
            "Battery" if power.percent.is_none() && read(&supply.join("scope")) != "Device" => {
                power.percent = read(&supply.join("capacity")).parse().ok();
                power.full = read(&supply.join("status")) == "Full";
            }
            _ => {}
        }
    }
    power
}

#[derive(Default)]
struct PowerWatch {
    last: Power,
    /// Lowest warning already given during this discharge.
    warned: Option<u32>,
}

impl PowerWatch {
    fn update(&mut self, now: Power, first: bool) -> Vec<Request> {
        let mut out = Vec::new();
        let level = now
            .percent
            .map(|p| format!("Battery {p}%"))
            .unwrap_or_default();
        if !first && now.plugged.is_some() && now.plugged != self.last.plugged {
            out.push(if now.plugged == Some(true) {
                event(POWER_ID, '\u{f06a5}', "Charger connected", level.clone())
            } else {
                event(POWER_ID, '\u{f06a6}', "Charger disconnected", level.clone())
            });
        }
        if !first && now.full && !self.last.full && now.plugged != Some(false) {
            out.push(event(
                BATTERY_ID,
                '\u{f0079}',
                "Battery full",
                "You can unplug the charger".into(),
            ));
        }
        match (now.plugged, now.percent) {
            (Some(false), Some(percent)) => {
                let threshold = [EMPTY_BATTERY, LOW_BATTERY]
                    .into_iter()
                    .find(|&t| percent <= t);
                if let Some(threshold) = threshold {
                    if self.warned.is_none_or(|w| threshold < w) {
                        self.warned = Some(threshold);
                        let mut warning = event(
                            BATTERY_ID,
                            '\u{f0083}',
                            "Battery low",
                            format!("{percent}% remaining"),
                        );
                        if threshold == EMPTY_BATTERY {
                            warning.urgency = Urgency::Critical;
                        }
                        out.push(warning);
                    }
                }
            }
            _ => self.warned = None,
        }
        self.last = now;
        out
    }
}

/// Physical interfaces and whether each is up, with `true` for Wi-Fi.
fn read_links(sys: &Path) -> HashMap<String, (bool, bool)> {
    entries(&sys.join("class/net"))
        .into_iter()
        // Virtual ones (loopback, bridges, VPN tunnels) have no device.
        .filter(|iface| iface.join("device").exists())
        .filter_map(|iface| {
            let name = iface.file_name()?.to_str()?.to_string();
            let wifi = iface.join("wireless").exists() || iface.join("phy80211").exists();
            let up = read(&iface.join("operstate")) == "up";
            Some((name, (wifi, up)))
        })
        .collect()
}

struct Link {
    wifi: bool,
    /// The state last reported, and the network name it had.
    up: bool,
    network: String,
    /// Samples in a row that showed a different state.
    pending: u32,
    id: u32,
}

#[derive(Default)]
struct LinkWatch {
    links: HashMap<String, Link>,
    started: bool,
}

impl LinkWatch {
    /// `lookup` names the network an interface is connected to.
    fn update(
        &mut self,
        now: &HashMap<String, (bool, bool)>,
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Vec<Request> {
        let mut names: Vec<String> = now.keys().chain(self.links.keys()).cloned().collect();
        names.sort();
        names.dedup();
        let mut out = Vec::new();
        for name in names {
            let (wifi, up) = match now.get(&name) {
                Some(&state) => state,
                // An unplugged adapter is a lost connection.
                None => (self.links[&name].wifi, false),
            };
            let id = NETWORK_ID - self.links.len() as u32;
            let started = self.started;
            let link = self.links.entry(name.clone()).or_insert_with(|| Link {
                wifi,
                up: up && !started,
                network: if up && !started {
                    lookup(&name).unwrap_or_default()
                } else {
                    String::new()
                },
                pending: 0,
                id,
            });
            if up == link.up {
                link.pending = 0;
                continue;
            }
            link.pending += 1;
            if link.pending < LINK_SAMPLES {
                continue;
            }
            link.pending = 0;
            link.up = up;
            if up {
                link.network = lookup(&name).unwrap_or_default();
            }
            let body = if link.network.is_empty() {
                name.clone()
            } else {
                link.network.clone()
            };
            let (glyph, summary) = match (link.wifi, up) {
                (true, true) => ('\u{f05a9}', "Wi-Fi connected"),
                (true, false) => ('\u{f05aa}', "Wi-Fi disconnected"),
                (false, true) => ('\u{f0200}', "Ethernet connected"),
                (false, false) => ('\u{f0202}', "Ethernet disconnected"),
            };
            out.push(event(link.id, glyph, summary, body));
        }
        self.started = true;
        out
    }
}

fn network_name(interface: &str) -> Option<String> {
    let output = crate::network::output_with_timeout(
        Command::new(crate::config::DEFAULT_CONFIG.nmcli_cmd).args([
            "-t",
            "-f",
            "DEVICE,TYPE,STATE,CONNECTION",
            "device",
            "status",
        ]),
        Duration::from_millis(1000),
    )
    .ok()?;
    crate::network::parse_devices(&String::from_utf8_lossy(&output.stdout))
        .into_iter()
        .find(|d| d.name == interface)
        .map(|d| d.connection)
        .filter(|c| !c.is_empty() && c != "--")
}

/// One regular file a watched program has open.
#[derive(Debug)]
struct OpenFile {
    path: PathBuf,
    write: bool,
    position: u64,
    size: u64,
}

fn open_file(process: &Path, fd: &str) -> Option<OpenFile> {
    let link = process.join("fd").join(fd);
    let path = fs::read_link(&link).ok()?;
    if ["/dev", "/proc", "/sys"]
        .iter()
        .any(|p| path.starts_with(p))
        || path.components().any(|c| c.as_os_str() == ".cache")
    {
        return None;
    }
    let info = read(&process.join("fdinfo").join(fd));
    let field = |name: &str| {
        info.lines()
            .find_map(|l| l.strip_prefix(name))
            .map(str::trim)
    };
    let position = field("pos:")?.parse().ok()?;
    let flags = u32::from_str_radix(field("flags:")?, 8).ok()?;
    // Appending writers are logs.
    if flags & 0o2000 != 0 {
        return None;
    }
    let write = match flags & 3 {
        0 => false,
        1 => true,
        _ => return None,
    };
    let meta = fs::metadata(&link).ok().filter(fs::Metadata::is_file)?;
    Some(OpenFile {
        path,
        write,
        position,
        size: meta.size(),
    })
}

/// Destinations being filled right now, with their source and its size, per
/// program. A copy is a file read and a file written at about the same
/// position. rsync does the two in different processes, hence per program.
fn copies_in_progress(proc: &Path, programs: &[String]) -> HashMap<String, Vec<Copied>> {
    let mut files: HashMap<String, Vec<OpenFile>> = HashMap::new();
    for process in entries(proc) {
        let program = read(&process.join("comm"));
        if !programs.contains(&program) {
            continue;
        }
        let open = entries(&process.join("fd"))
            .iter()
            .filter_map(|fd| fd.file_name()?.to_str())
            // Redirected stdin, stdout and stderr are logs, not copies.
            .filter(|fd| !matches!(*fd, "0" | "1" | "2") || program == "dd")
            .filter_map(|fd| open_file(&process, fd))
            .collect::<Vec<_>>();
        files.entry(program).or_default().extend(open);
    }
    files
        .into_iter()
        .filter_map(|(program, open)| {
            let copies: Vec<Copied> = open
                .iter()
                // The size, not the position: `cp` copies a whole file in one
                // kernel call, and positions only move when it returns.
                .filter(|w| w.write && w.size > 0)
                .filter_map(|w| {
                    let source = open.iter().find(|r| {
                        !r.write
                            && r.path != w.path
                            && r.size >= MIN_COPY
                            && r.size >= w.size
                            && r.position.abs_diff(w.position) <= COPY_SLACK
                    })?;
                    Some(Copied {
                        destination: w.path.clone(),
                        source: source.path.clone(),
                        size: source.size,
                    })
                })
                .collect();
            (!copies.is_empty()).then_some((program, copies))
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Copied {
    destination: PathBuf,
    source: PathBuf,
    size: u64,
}

impl Copied {
    fn complete(&self) -> bool {
        if let Ok(meta) = fs::metadata(&self.destination) {
            return meta.len() >= self.size;
        }
        // Temporary names are renamed when the file is done: GIO's
        // `.goutputstream-XXXXXX` and rsync's `.name.XXXXXX`.
        let Some(name) = self.destination.file_name().and_then(|n| n.to_str()) else {
            return false;
        };
        if name.starts_with(".goutputstream-") {
            return true;
        }
        name.strip_prefix('.')
            .and_then(|n| n.rsplit_once('.'))
            .and_then(|(real, _)| fs::metadata(self.destination.with_file_name(real)).ok())
            .is_some_and(|meta| meta.len() >= self.size)
    }
}

fn human_size(bytes: u64) -> String {
    let (value, unit) = match bytes {
        b if b >= 1 << 30 => (b as f64 / f64::from(1 << 30), "GB"),
        b => (b as f64 / f64::from(1 << 20), "MB"),
    };
    format!("{value:.1} {unit}")
}

#[derive(Default)]
struct Job {
    files: Vec<Copied>,
    quiet: u32,
}

impl Job {
    fn report(&self) -> Option<Request> {
        let first = self.files.first()?;
        let name = first
            .source
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let failed = self.files.iter().any(|f| !f.complete());
        let body = match (failed, self.files.len()) {
            (true, _) => format!("{name} may be incomplete"),
            (false, 1) => format!("{name} ({})", human_size(first.size)),
            (false, _) => format!("{name} and other files"),
        };
        Some(if failed {
            event(0, '\u{f0026}', "Copy stopped", body)
        } else {
            event(0, '\u{f018f}', "Copy finished", body)
        })
    }
}

#[derive(Default)]
struct CopyWatch {
    jobs: HashMap<String, Job>,
}

impl CopyWatch {
    fn update(&mut self, now: HashMap<String, Vec<Copied>>) -> Vec<Request> {
        for job in self.jobs.values_mut() {
            job.quiet += 1;
        }
        for (program, copies) in now {
            let job = self.jobs.entry(program).or_default();
            job.quiet = 0;
            for copy in copies {
                if !job.files.iter().any(|f| f.destination == copy.destination) {
                    job.files.push(copy);
                }
            }
        }
        let mut out = Vec::new();
        self.jobs.retain(|_, job| {
            if job.quiet < QUIET_SAMPLES {
                return true;
            }
            out.extend(job.report());
            false
        });
        out
    }
}

/// Samples the system on a timer and turns changes into notifications.
pub struct Monitor {
    sys: PathBuf,
    proc: PathBuf,
    programs: Vec<String>,
    power: PowerWatch,
    links: LinkWatch,
    copies: CopyWatch,
    first: bool,
    pub next: Instant,
}

impl Monitor {
    pub fn new() -> Self {
        let extra = std::env::var("RWM_COPY_PROGRAMS").unwrap_or_default();
        let programs = COPY_PROGRAMS
            .iter()
            .copied()
            .chain(extra.split(','))
            .map(str::trim)
            .filter(|p| !p.is_empty())
            // The kernel keeps only 15 bytes of a program name.
            .map(|p| p.chars().take(15).collect())
            .collect();
        Self {
            sys: "/sys".into(),
            proc: "/proc".into(),
            programs,
            power: PowerWatch::default(),
            links: LinkWatch::default(),
            copies: CopyWatch::default(),
            first: true,
            next: Instant::now(),
        }
    }

    /// The events since the last sample, if one is due.
    pub fn poll(&mut self, now: Instant) -> Vec<Request> {
        if now < self.next {
            return Vec::new();
        }
        let mut out = self.power.update(read_power(&self.sys), self.first);
        out.extend(self.links.update(&read_links(&self.sys), network_name));
        out.extend(
            self.copies
                .update(copies_in_progress(&self.proc, &self.programs)),
        );
        self.first = false;
        self.next = now + TICK;
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn power(plugged: bool, percent: u32) -> Power {
        Power {
            plugged: Some(plugged),
            percent: Some(percent),
            full: false,
        }
    }

    fn summaries(requests: &[Request]) -> Vec<&str> {
        requests.iter().map(|r| r.summary.as_str()).collect()
    }

    #[test]
    fn cord_and_low_battery_are_each_reported_once() {
        let mut watch = PowerWatch::default();
        assert!(watch.update(power(true, 50), true).is_empty());
        assert_eq!(
            summaries(&watch.update(power(false, 50), false)),
            ["Charger disconnected"]
        );
        assert_eq!(
            summaries(&watch.update(power(false, 19), false)),
            ["Battery low"]
        );
        assert!(watch.update(power(false, 18), false).is_empty());
        let critical = watch.update(power(false, 9), false);
        assert_eq!(critical[0].urgency, Urgency::Critical);
        assert_eq!(
            summaries(&watch.update(power(true, 9), false)),
            ["Charger connected"]
        );
        // A desktop without an adapter stays silent.
        assert!(watch.update(Power::default(), false).is_empty());
    }

    #[test]
    fn links_must_settle_and_remember_the_network_name() {
        let mut watch = LinkWatch::default();
        let state = |up| HashMap::from([("wlan0".to_string(), (true, up))]);
        let name = |_: &str| Some("Home".to_string());
        assert!(watch.update(&state(true), name).is_empty());
        assert!(watch.update(&state(false), name).is_empty());
        assert!(watch.update(&state(true), name).is_empty());
        assert!(watch.update(&state(false), name).is_empty());
        assert!(watch.update(&state(false), name).is_empty());
        let lost = watch.update(&state(false), |_| None);
        assert_eq!(summaries(&lost), ["Wi-Fi disconnected"]);
        assert_eq!(lost[0].body, "Home");
        assert!(watch.update(&state(true), name).is_empty());
        assert!(watch.update(&state(true), name).is_empty());
        let back = watch.update(&state(true), name);
        assert_eq!(summaries(&back), ["Wi-Fi connected"]);
        assert_eq!(back[0].replaces_id, lost[0].replaces_id);
    }

    #[test]
    fn a_copy_is_reported_after_it_ends_and_a_short_file_is_flagged() {
        let dir = std::env::temp_dir().join(format!("rwm-copy-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let done = dir.join("done.bin");
        fs::write(&done, [0; 16]).unwrap();
        for (size, summary) in [(16, "Copy finished"), (17, "Copy stopped")] {
            let mut watch = CopyWatch::default();
            let copy = Copied {
                destination: done.clone(),
                source: "/src/film.mkv".into(),
                size,
            };
            let running = HashMap::from([("cp".to_string(), vec![copy])]);
            assert!(watch.update(running).is_empty());
            assert!(watch.update(HashMap::new()).is_empty());
            assert_eq!(summaries(&watch.update(HashMap::new())), [summary]);
        }
        fs::remove_dir_all(dir).unwrap();
    }
}
