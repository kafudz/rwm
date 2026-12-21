//! System metric sampling: /proc and command-backed module values.

#![allow(clippy::cast_possible_truncation)]
use super::*;

#[derive(Default)]
pub struct Sampler {
    previous_cpu: Option<(u64, u64)>,
    last_sample: Vec<Option<Instant>>,
    last_values: Vec<String>,
    last_metrics: Vec<Option<u8>>,
    previous_networks: Vec<Option<(Instant, u64, u64)>>,
}

impl Sampler {
    /// Sample due modules and return a versioned structured snapshot for X11.
    pub fn sample_wire(&mut self) -> String {
        encode_modules(&self.sample_modules())
    }

    /// Sample due modules and return their current display string. Modules are
    /// grouped in left/center/right order; groups are separated by a small gap.
    pub fn sample(&mut self) -> String {
        let modules = self.sample_modules();
        modules
            .iter()
            .map(|module| module.text.as_str())
            .collect::<Vec<_>>()
            .join("  ")
    }

    /// Return structured module values. The legacy `sample()` API remains
    /// available for the current xsetroot status-property integration.
    pub fn sample_modules(&mut self) -> Vec<ModuleValue> {
        if self.last_sample.len() != MODULES.len() {
            self.last_sample = vec![None; MODULES.len()];
            self.last_values = vec![String::new(); MODULES.len()];
            self.last_metrics = vec![None; MODULES.len()];
            self.previous_networks = vec![None; MODULES.len()];
        }
        let now = Instant::now();
        for (index, module) in MODULES.iter().enumerate() {
            let settings = effective_settings(module);
            if !settings.enabled {
                self.last_values[index].clear();
                self.last_metrics[index] = None;
                continue;
            }
            let due = self.last_sample[index]
                .map(|last| now.saturating_duration_since(last) >= settings.interval)
                .unwrap_or(true);
            if !due {
                continue;
            }
            let (value, metric) = match module.kind {
                ModuleKind::Cpu => {
                    let metric = self.cpu_percent();
                    (metric.map(|v| format!("{v:>2}%")), metric)
                }
                ModuleKind::Memory => {
                    let metric = memory_percent();
                    (metric.map(|v| format!("{v:>2}%")), metric)
                }
                ModuleKind::Temperature => {
                    let metric = thermal_celsius();
                    (
                        metric.map(|v| format!("{v}°C")),
                        metric.map(|v| v.clamp(0, 100) as u8),
                    )
                }
                ModuleKind::Battery => {
                    let reading = battery_percent();
                    (
                        reading.map(|(v, charging)| {
                            format!("{v:>2}%{}", if charging { "+" } else { "" })
                        }),
                        reading.map(|(v, _)| v),
                    )
                }
                ModuleKind::Network { interface } => {
                    let reading = network_counters(interface);
                    let formatted = reading.and_then(|(rx, tx)| {
                        let now = Instant::now();
                        let previous = self.previous_networks[index].replace((now, rx, tx));
                        previous.map(|(then, old_rx, old_tx)| {
                            let seconds =
                                now.saturating_duration_since(then).as_secs_f64().max(0.001);
                            format!(
                                "↓{} ↑{}",
                                format_rate(rx.saturating_sub(old_rx) as f64 / seconds),
                                format_rate(tx.saturating_sub(old_tx) as f64 / seconds)
                            )
                        })
                    });
                    (formatted, None)
                }
                ModuleKind::Script { argv, timeout_ms } => {
                    let value = run_script(argv, timeout_ms);
                    let metric = value.as_deref().and_then(parse_percent_metric);
                    (value, metric)
                }
            };
            self.last_metrics[index] = metric;
            let value = value.map(|value| sanitize_display_value(&value));
            self.last_values[index] =
                render_module_value(module, value.as_deref()).unwrap_or_default();
            self.last_sample[index] = Some(now);
        }

        let mut values: Vec<ModuleValue> = MODULES
            .iter()
            .zip(self.last_values.iter())
            .enumerate()
            .filter_map(|(index, (module, value))| {
                let settings = effective_settings(module);
                if !settings.enabled || value.is_empty() {
                    return None;
                }
                Some(ModuleValue {
                    name: module.name,
                    text: value.clone(),
                    order: settings.order,
                    priority: settings.priority,
                    alignment: settings.alignment,
                    foreground: module_foreground(module, self.last_metrics[index]) & 0x00ff_ffff,
                    background: module.background & 0x00ff_ffff,
                    click: module.click,
                    scroll_up: module.scroll_up,
                    scroll_down: module.scroll_down,
                })
            })
            .collect();
        sort_configured_modules(&mut values);
        values
    }

    pub(super) fn cpu_percent(&mut self) -> Option<u8> {
        let line = fs::read_to_string("/proc/stat").ok()?;
        let first = line.lines().find(|line| line.starts_with("cpu "))?;
        let mut values = first.split_whitespace().skip(1).map(str::parse::<u64>);
        let user = values.next()?.ok()?;
        let nice = values.next()?.ok()?;
        let system = values.next()?.ok()?;
        let idle = values.next()?.ok()?;
        let iowait = values.next().and_then(Result::ok).unwrap_or(0);
        let irq = values.next().and_then(Result::ok).unwrap_or(0);
        let softirq = values.next().and_then(Result::ok).unwrap_or(0);
        let steal = values.next().and_then(Result::ok).unwrap_or(0);
        let idle_all = idle.saturating_add(iowait);
        let total = user
            .saturating_add(nice)
            .saturating_add(system)
            .saturating_add(idle_all)
            .saturating_add(irq)
            .saturating_add(softirq)
            .saturating_add(steal);
        let current = (total, idle_all);
        let result = self.previous_cpu.and_then(|(old_total, old_idle)| {
            let total_delta = total.checked_sub(old_total)?;
            let idle_delta = idle_all.checked_sub(old_idle)?;
            (total_delta > 0).then(|| {
                (((total_delta.saturating_sub(idle_delta)) as f64 / total_delta as f64) * 100.0)
                    .round()
                    .clamp(0.0, 100.0) as u8
            })
        });
        self.previous_cpu = Some(current);
        result
    }
}

/// Apply a local formatting template. The template is trusted compile-time
/// configuration; collector output is sanitized before interpolation.
pub(super) fn format_module_text(spec: &ModuleSpec, value: &str) -> String {
    let rendered = spec
        .format
        .replace("{name}", spec.name)
        .replace("{icon}", spec.icon)
        .replace("{value}", value);
    sanitize_display_value(&rendered)
}

pub(super) fn render_module_value(spec: &ModuleSpec, value: Option<&str>) -> Option<String> {
    match value.filter(|value| !value.is_empty()) {
        Some(value) => Some(format_module_text(spec, value)),
        None if spec.hide_when_empty => None,
        None => Some(format_module_text(spec, "--")),
    }
}

pub(super) fn alignment_rank(alignment: Alignment) -> u8 {
    match alignment {
        Alignment::Left => 0,
        Alignment::Center => 1,
        Alignment::Right => 2,
    }
}

/// Stable sort by alignment group, then explicit user-configured order. Ties
/// retain the order in which modules were declared in `MODULES`.
pub(super) fn sort_configured_modules(values: &mut [ModuleValue]) {
    values.sort_by_key(|value| (alignment_rank(value.alignment), value.order));
}

pub(super) fn module_foreground(spec: &ModuleSpec, metric: Option<u8>) -> u32 {
    let Some(value) = metric else {
        return spec.foreground;
    };
    let is_critical = spec
        .critical_at
        .is_some_and(|threshold| match spec.threshold_direction {
            ThresholdDirection::HigherIsWorse => value >= threshold,
            ThresholdDirection::LowerIsWorse => value <= threshold,
        });
    if is_critical {
        return spec.critical_foreground;
    }
    let is_warning = spec
        .warning_at
        .is_some_and(|threshold| match spec.threshold_direction {
            ThresholdDirection::HigherIsWorse => value >= threshold,
            ThresholdDirection::LowerIsWorse => value <= threshold,
        });
    if is_warning {
        spec.warning_foreground
    } else {
        spec.foreground
    }
}

/// Extract a bounded percentage metric from script output such as `Volume 42%`.
pub(super) fn parse_percent_metric(value: &str) -> Option<u8> {
    value
        .split('%')
        .next()?
        .split_whitespace()
        .last()?
        .parse::<u8>()
        .ok()
        .filter(|v| *v <= 100)
}

/// Keep arbitrary script output safe and predictable for a single-line bar.
/// Control characters (including embedded newlines and terminal escapes) are
/// discarded, whitespace is collapsed, and output is bounded by Unicode chars.
pub(super) fn sanitize_display_value(value: &str) -> String {
    value
        .chars()
        .filter(|ch| !ch.is_control())
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(128)
        .collect()
}

pub(super) fn run_script(argv: &[&str], timeout_ms: u64) -> Option<String> {
    let (program, args) = argv.split_first()?;
    let mut command = Command::new(program);
    command
        .args(args)
        // Give each status script a private process group. This lets timeout
        // cleanup terminate grandchildren that inherited stdout as well as
        // the direct child, so the output reader can never wait forever for
        // an inherited pipe descriptor.
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = command.spawn().ok()?;
    // Drain stdout concurrently so a script cannot deadlock by filling its
    // pipe. Bound retained output to 4 KiB regardless of what it prints.
    let stdout = child.stdout.take()?;
    let reader = thread::Builder::new()
        .name("rwm-module-output".into())
        .spawn(move || {
            let mut stdout = stdout;
            // Continue draining after the display limit. Stopping at 4 KiB
            // would close the pipe early and could block a verbose child until
            // its timeout while it is still writing stdout.
            let mut bytes = Vec::with_capacity(4096);
            let mut chunk = [0u8; 1024];
            loop {
                match stdout.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(count) => {
                        let remaining = 4096usize.saturating_sub(bytes.len());
                        bytes.extend_from_slice(&chunk[..count.min(remaining)]);
                    }
                }
            }
            String::from_utf8_lossy(&bytes).trim().to_owned()
        });
    let Ok(reader) = reader else {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    };
    let deadline = Instant::now() + Duration::from_millis(timeout_ms.clamp(50, 5_000));
    let mut delay = Duration::from_millis(2);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                // A script that daemonizes or backgrounds a helper must not
                // leave that helper holding the captured stdout pipe open.
                // The process group is isolated above, so this cannot signal
                // unrelated desktop applications.
                terminate_script_group(child.id());
                let text = reader.join().ok()?;
                return (status.success() && !text.is_empty()).then_some(text);
            }
            Ok(None) if Instant::now() < deadline => {
                thread::sleep(delay);
                delay = (delay * 2).min(Duration::from_millis(50));
            }
            Ok(None) | Err(_) => {
                terminate_script_group(child.id());
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return None;
            }
        }
    }
}

/// Terminate every process in a status script's private process group. A
/// group may already have disappeared by the time the direct child is reaped;
/// that is an expected race and does not affect the sampler.
pub(super) fn terminate_script_group(pid: u32) {
    let Some(group) = i32::try_from(pid).ok().and_then(Pid::from_raw) else {
        return;
    };
    if let Err(error) = kill_process_group(group, Signal::KILL) {
        if error != rustix::io::Errno::SRCH {
            tracing::debug!("could not terminate status-script process group {pid}: {error}");
        }
    }
}

/// Read byte counters from Linux procfs. The default aggregates all active
/// non-loopback interfaces; an explicit interface keeps the module stable on
/// machines with VPNs, docks, or multiple network devices.
pub(super) fn network_counters(interface: Option<&str>) -> Option<(u64, u64)> {
    let contents = fs::read_to_string("/proc/net/dev").ok()?;
    let mut rx_total = 0u64;
    let mut tx_total = 0u64;
    let mut found = false;
    for line in contents.lines().skip(2) {
        let (name, counters) = line.split_once(':')?;
        let name = name.trim();
        if name == "lo" || interface.is_some_and(|wanted| wanted != name) {
            continue;
        }
        let mut fields = counters.split_whitespace();
        let rx = fields.next()?.parse::<u64>().ok()?;
        let tx = fields.nth(7)?.parse::<u64>().ok()?;
        rx_total = rx_total.saturating_add(rx);
        tx_total = tx_total.saturating_add(tx);
        found = true;
    }
    found.then_some((rx_total, tx_total))
}

pub(super) fn format_rate(bytes_per_second: f64) -> String {
    const UNITS: [&str; 4] = ["B", "K", "M", "G"];
    let mut value = bytes_per_second.max(0.0);
    let mut unit = 0usize;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{value:.0}{}", UNITS[unit])
    } else {
        format!("{value:.1}{}", UNITS[unit])
    }
}

pub(super) fn memory_percent() -> Option<u8> {
    let contents = fs::read_to_string("/proc/meminfo").ok()?;
    let mut total = None;
    let mut available = None;
    for line in contents.lines() {
        if let Some(value) = line.strip_prefix("MemTotal:") {
            total = value.split_whitespace().next()?.parse::<u64>().ok();
        } else if let Some(value) = line.strip_prefix("MemAvailable:") {
            available = value.split_whitespace().next()?.parse::<u64>().ok();
        }
    }
    let total = total?;
    let used = total.saturating_sub(available?);
    (total > 0).then(|| {
        ((used as f64 / total as f64) * 100.0)
            .round()
            .clamp(0.0, 100.0) as u8
    })
}

/// Highest thermal-zone temperature (whole °C) from sysfs `temp` files
/// (millidegrees). `None` when no readable zone exists.
pub(super) fn thermal_celsius() -> Option<i32> {
    let entries = fs::read_dir("/sys/class/thermal").ok()?;
    let mut best: Option<i32> = None;
    for entry in entries.flatten() {
        let Ok(text) = fs::read_to_string(entry.path().join("temp")) else {
            continue;
        };
        let Ok(milli) = text.trim().parse::<i64>() else {
            continue;
        };
        let celsius = (milli / 1000) as i32;
        best = Some(best.map_or(celsius, |b| b.max(celsius)));
    }
    best
}

pub(super) fn battery_percent() -> Option<(u8, bool)> {
    let entries = fs::read_dir("/sys/class/power_supply").ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(kind) = fs::read_to_string(path.join("type")) else {
            continue;
        };
        if kind.trim() != "Battery" {
            continue;
        }
        let Ok(capacity_text) = fs::read_to_string(path.join("capacity")) else {
            continue;
        };
        let Ok(capacity) = capacity_text.trim().parse::<u8>() else {
            continue;
        };
        let status = fs::read_to_string(path.join("status")).unwrap_or_default();
        return Some((
            capacity.min(100),
            status.trim().eq_ignore_ascii_case("charging"),
        ));
    }
    None
}
