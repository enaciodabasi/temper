//! Remote board probing over SSH: architecture, CPU noise state, `taskset`, and thermals.

use std::collections::BTreeMap;

use crate::analyzers::failure;
use crate::bench::noise::Noise;
use crate::error::{Error, Result};
use crate::remote::ssh::SshSession;

/// Hardware and noise snapshot probed from a remote board before benchmarking.
#[derive(Debug, Clone, PartialEq)]
pub struct RemoteInfo {
    pub arch: String,
    pub kernel: String,
    pub cpu_model: Option<String>,
    pub has_taskset: bool,
    pub noise: Noise,
    pub thermal: ThermalSnapshot,
}

/// Point-in-time thermal and CPU frequency snapshot for throttling detection.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ThermalSnapshot {
    /// Highest thermal zone temperature in degrees Celsius, if readable.
    pub max_temp_c: Option<f64>,
    /// Current CPU frequency of the probed core in MHz, if readable.
    pub cur_freq_mhz: Option<f64>,
    /// Maximum CPU frequency of the probed core in MHz, if readable.
    pub max_freq_mhz: Option<f64>,
}

impl RemoteInfo {
    /// Environment key/value pairs describing the remote board for `report.json` / `report.md`.
    pub fn environment(&self, remote_name: &str, host: &str) -> BTreeMap<String, String> {
        let mut env = BTreeMap::new();
        env.insert("remote".into(), remote_name.to_owned());
        env.insert("remote_host".into(), host.to_owned());
        env.insert("remote_arch".into(), self.arch.clone());
        env.insert("remote_kernel".into(), self.kernel.clone());
        if let Some(model) = &self.cpu_model {
            env.insert("remote_cpu".into(), model.clone());
        }
        if let Some(mhz) = self.thermal.max_freq_mhz {
            env.insert("remote_cpu_max_mhz".into(), format!("{mhz:.0}"));
        }
        if let Some(temp) = self.thermal.max_temp_c {
            env.insert("remote_temp_c".into(), format!("{temp:.1}"));
        }
        env
    }
}

/// Compares before/after thermal snapshots and returns warnings if throttling likely occurred.
pub fn thermal_warnings(before: &ThermalSnapshot, after: &ThermalSnapshot) -> Vec<String> {
    let mut warnings = Vec::new();
    if let Some(temp) = after.max_temp_c {
        if temp >= 80.0 {
            warnings.push(format!(
                "remote board temperature reached {temp:.1}°C; thermal throttling may affect results"
            ));
        }
    }
    if let (Some(start), Some(end)) = (before.cur_freq_mhz, after.cur_freq_mhz) {
        if start > 0.0 && end < start * 0.90 {
            warnings.push(format!(
                "remote CPU frequency dropped from {start:.0} MHz to {end:.0} MHz during run (possible throttling)"
            ));
        }
    }
    warnings
}

/// Probes architecture, noise, `taskset`, and thermals in a single SSH round-trip.
pub fn probe_remote(session: &SshSession<'_>, cpu: Option<u32>) -> Result<RemoteInfo> {
    let core = cpu.unwrap_or(0);
    let script = format!(
        "printf 'ARCH=%s\\n' \"$(uname -m 2>/dev/null || echo unknown)\"; \
         printf 'KERNEL=%s\\n' \"$(uname -r 2>/dev/null || echo unknown)\"; \
         printf 'CPUS=%s\\n' \"$(nproc 2>/dev/null || getconf _NPROCESSORS_ONLN 2>/dev/null || echo 1)\"; \
         printf 'LOADAVG=%s\\n' \"$(cat /proc/loadavg 2>/dev/null)\"; \
         for f in /sys/devices/system/cpu/cpu[0-9]*/cpufreq/scaling_governor; do [ -r \"$f\" ] && printf 'GOVERNOR=%s\\n' \"$(cat \"$f\")\"; done; \
         [ -r /sys/devices/system/cpu/intel_pstate/no_turbo ] && printf 'NO_TURBO=%s\\n' \"$(cat /sys/devices/system/cpu/intel_pstate/no_turbo)\"; \
         [ -r /sys/devices/system/cpu/cpufreq/boost ] && printf 'BOOST=%s\\n' \"$(cat /sys/devices/system/cpu/cpufreq/boost)\"; \
         if command -v taskset >/dev/null 2>&1; then printf 'TASKSET=yes\\n'; else printf 'TASKSET=no\\n'; fi; \
         model=$(grep -m1 -E '^(model name|Model|Hardware)[[:space:]]*:' /proc/cpuinfo 2>/dev/null | sed 's/^[^:]*:[[:space:]]*//'); \
         [ -n \"$model\" ] && printf 'CPU_MODEL=%s\\n' \"$model\"; \
         [ -r /sys/devices/system/cpu/cpu{core}/cpufreq/cpuinfo_max_freq ] && printf 'MAX_FREQ_KHZ=%s\\n' \"$(cat /sys/devices/system/cpu/cpu{core}/cpufreq/cpuinfo_max_freq)\"; \
         [ -r /sys/devices/system/cpu/cpu{core}/cpufreq/scaling_cur_freq ] && printf 'CUR_FREQ_KHZ=%s\\n' \"$(cat /sys/devices/system/cpu/cpu{core}/cpufreq/scaling_cur_freq)\"; \
         for t in /sys/class/thermal/thermal_zone*/temp; do [ -r \"$t\" ] && printf 'TEMP_MC=%s\\n' \"$(cat \"$t\")\"; done; \
         true"
    );
    let out = session.exec(&script)?;
    if !out.success() {
        return Err(Error::Environment(format!(
            "failed to probe remote {}: {}",
            session.host(),
            failure(&out)
        )));
    }
    Ok(parse_probe_output(&String::from_utf8_lossy(&out.stdout)))
}

/// Samples current remote CPU frequency and temperature (best-effort; returns default on failure).
pub fn probe_thermals(session: &SshSession<'_>, cpu: Option<u32>) -> ThermalSnapshot {
    let core = cpu.unwrap_or(0);
    let script = format!(
        "[ -r /sys/devices/system/cpu/cpu{core}/cpufreq/cpuinfo_max_freq ] && printf 'MAX_FREQ_KHZ=%s\\n' \"$(cat /sys/devices/system/cpu/cpu{core}/cpufreq/cpuinfo_max_freq)\"; \
         [ -r /sys/devices/system/cpu/cpu{core}/cpufreq/scaling_cur_freq ] && printf 'CUR_FREQ_KHZ=%s\\n' \"$(cat /sys/devices/system/cpu/cpu{core}/cpufreq/scaling_cur_freq)\"; \
         for t in /sys/class/thermal/thermal_zone*/temp; do [ -r \"$t\" ] && printf 'TEMP_MC=%s\\n' \"$(cat \"$t\")\"; done; \
         true"
    );
    match session.exec(&script) {
        Ok(out) if out.success() => {
            parse_probe_output(&String::from_utf8_lossy(&out.stdout)).thermal
        }
        _ => ThermalSnapshot::default(),
    }
}

/// Parses key=value lines emitted by [`probe_remote`] or [`probe_thermals`].
pub fn parse_probe_output(stdout: &str) -> RemoteInfo {
    let mut arch = "unknown".to_owned();
    let mut kernel = "unknown".to_owned();
    let mut cpus: usize = 1;
    let mut load: Option<f64> = None;
    let mut governors: Vec<String> = Vec::new();
    let mut no_turbo: Option<String> = None;
    let mut boost_raw: Option<String> = None;
    let mut has_taskset = false;
    let mut cpu_model: Option<String> = None;
    let mut max_freq_mhz: Option<f64> = None;
    let mut cur_freq_mhz: Option<f64> = None;
    let mut max_temp_c: Option<f64> = None;

    for line in stdout.lines() {
        let Some((key, val)) = line.split_once('=') else {
            continue;
        };
        let val = val.trim();
        if val.is_empty() {
            continue;
        }
        match key {
            "ARCH" => arch = val.to_owned(),
            "KERNEL" => kernel = val.to_owned(),
            "CPUS" => {
                if let Ok(n) = val.parse::<usize>() {
                    cpus = n.max(1);
                }
            }
            "LOADAVG" => {
                load = val.split_whitespace().next().and_then(|s| s.parse().ok());
            }
            "GOVERNOR" => governors.push(val.to_owned()),
            "NO_TURBO" => no_turbo = Some(val.to_owned()),
            "BOOST" => boost_raw = Some(val.to_owned()),
            "TASKSET" => has_taskset = val == "yes",
            "CPU_MODEL" => cpu_model = Some(val.to_owned()),
            "MAX_FREQ_KHZ" => {
                if let Ok(khz) = val.parse::<f64>() {
                    max_freq_mhz = Some(khz / 1000.0);
                }
            }
            "CUR_FREQ_KHZ" => {
                if let Ok(khz) = val.parse::<f64>() {
                    cur_freq_mhz = Some(khz / 1000.0);
                }
            }
            "TEMP_MC" => {
                if let Ok(mc) = val.parse::<f64>() {
                    let c = mc / 1000.0;
                    max_temp_c = Some(max_temp_c.map_or(c, |prev| prev.max(c)));
                }
            }
            _ => {}
        }
    }

    governors.sort();
    governors.dedup();
    let boost = no_turbo
        .map(|v| v == "0")
        .or_else(|| boost_raw.map(|v| v == "1"));

    RemoteInfo {
        arch,
        kernel,
        cpu_model,
        has_taskset,
        noise: Noise {
            governors,
            boost,
            load,
            cpus,
        },
        thermal: ThermalSnapshot {
            max_temp_c,
            cur_freq_mhz,
            max_freq_mhz,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_arm64_board_probe_output() {
        let sample = "\
ARCH=aarch64
KERNEL=6.6.28-rpi-v8
CPUS=4
LOADAVG=0.12 0.08 0.05 1/180 4210
GOVERNOR=ondemand
GOVERNOR=ondemand
TASKSET=yes
CPU_MODEL=Raspberry Pi 4 Model B Rev 1.5
MAX_FREQ_KHZ=1800000
CUR_FREQ_KHZ=1800000
TEMP_MC=51200
TEMP_MC=48900
";
        let info = parse_probe_output(sample);
        assert_eq!(info.arch, "aarch64");
        assert_eq!(info.kernel, "6.6.28-rpi-v8");
        assert_eq!(info.noise.cpus, 4);
        assert_eq!(info.noise.governors, vec!["ondemand"]);
        assert_eq!(info.noise.load, Some(0.12));
        assert!(info.has_taskset);
        assert_eq!(
            info.cpu_model.as_deref(),
            Some("Raspberry Pi 4 Model B Rev 1.5")
        );
        assert_eq!(info.thermal.max_freq_mhz, Some(1800.0));
        assert_eq!(info.thermal.cur_freq_mhz, Some(1800.0));
        assert_eq!(info.thermal.max_temp_c, Some(51.2));
    }

    #[test]
    fn thermal_warnings_flag_high_temp_and_frequency_drop() {
        let before = ThermalSnapshot {
            max_temp_c: Some(55.0),
            cur_freq_mhz: Some(1800.0),
            max_freq_mhz: Some(1800.0),
        };
        let after = ThermalSnapshot {
            max_temp_c: Some(84.5),
            cur_freq_mhz: Some(1200.0),
            max_freq_mhz: Some(1800.0),
        };
        let warnings = thermal_warnings(&before, &after);
        assert_eq!(warnings.len(), 2);
        assert!(warnings[0].contains("84.5"));
        assert!(warnings[1].contains("1800 MHz"));
        assert!(warnings[1].contains("1200 MHz"));
    }

    #[test]
    fn thermal_warnings_quiet_when_stable() {
        let snap = ThermalSnapshot {
            max_temp_c: Some(60.0),
            cur_freq_mhz: Some(1800.0),
            max_freq_mhz: Some(1800.0),
        };
        assert!(thermal_warnings(&snap, &snap).is_empty());
    }
}
