//! System noise probe (R30): frequency governor, turbo or boost state, and load average.

use std::fs;
use std::path::Path;

/// What the probe found; `None` where the system does not say.
#[derive(Debug, Clone, PartialEq)]
pub struct Noise {
    /// Distinct `scaling_governor` values over all CPUs, sorted.
    pub governors: Vec<String>,
    pub boost: Option<bool>,
    /// 1-minute load average.
    pub load: Option<f64>,
    pub cpus: usize,
}

impl Noise {
    /// Reads `cpu_dir` (normally `/sys/devices/system/cpu`) and `loadavg` (normally
    /// `/proc/loadavg`). `cpus` decides what counts as high load.
    pub fn probe(cpu_dir: &Path, loadavg: &Path, cpus: usize) -> Noise {
        let read = |p: &Path| fs::read_to_string(p).ok().map(|s| s.trim().to_owned());
        let mut governors: Vec<String> = fs::read_dir(cpu_dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                name.strip_prefix("cpu")
                    .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            })
            .filter_map(|e| read(&e.path().join("cpufreq/scaling_governor")))
            .collect();
        governors.sort();
        governors.dedup();
        // intel_pstate says whether turbo is off; other drivers say whether boost is on.
        let boost = read(&cpu_dir.join("intel_pstate/no_turbo"))
            .map(|v| v == "0")
            .or_else(|| read(&cpu_dir.join("cpufreq/boost")).map(|v| v == "1"));
        let load = read(loadavg).and_then(|s| s.split_whitespace().next()?.parse().ok());
        Noise {
            governors,
            boost,
            load,
            cpus,
        }
    }

    /// Load above 10% of the CPUs counts as high.
    fn high_load(&self) -> bool {
        self.load.is_some_and(|l| l > self.cpus as f64 * 0.1)
    }

    /// One warning per noise source found.
    pub fn warnings(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        if !self.governors.is_empty() && self.governors != ["performance"] {
            warnings.push(format!(
                "CPU frequency governor is {}, not performance",
                self.governors.join(", ")
            ));
        }
        if self.boost == Some(true) {
            warnings.push("CPU turbo or boost is on".to_owned());
        }
        if self.high_load() {
            warnings.push(format!(
                "load average {:.2} is high for {} CPUs",
                self.load.unwrap_or_default(),
                self.cpus
            ));
        }
        warnings
    }

    /// The probe results for the report's environment.
    pub fn environment(&self) -> [(String, String); 3] {
        let unknown = || "unknown".to_owned();
        let governor = if self.governors.is_empty() {
            unknown()
        } else {
            self.governors.join(", ")
        };
        let boost = self
            .boost
            .map_or_else(unknown, |on| if on { "on" } else { "off" }.to_owned());
        let load = self
            .load
            .map_or_else(unknown, |l| format!("{l:.2} ({} CPUs)", self.cpus));
        [
            ("cpu_governor".to_owned(), governor),
            ("cpu_boost".to_owned(), boost),
            ("load_average".to_owned(), load),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probe(name: &str, cpus: usize) -> Noise {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/sysfs")
            .join(name);
        Noise::probe(&root.join("cpu"), &root.join("loadavg"), cpus)
    }

    // R30: a non-performance governor, boost and high load each warn, and all are recorded.
    #[test]
    fn r30_noisy_system_warns() {
        let noise = probe("noisy", 2);
        assert_eq!(noise.governors, ["powersave", "schedutil"]);
        assert_eq!(
            noise.warnings(),
            [
                "CPU frequency governor is powersave, schedutil, not performance",
                "CPU turbo or boost is on",
                "load average 0.90 is high for 2 CPUs",
            ]
        );
        assert_eq!(noise.environment()[2].1, "0.90 (2 CPUs)");
    }

    // R30: performance governor, turbo off and low load give no warning.
    #[test]
    fn r30_quiet_system_has_no_warnings() {
        let noise = probe("quiet", 2);
        assert!(noise.warnings().is_empty(), "{:?}", noise.warnings());
        let env: Vec<_> = noise.environment().into_iter().map(|(_, v)| v).collect();
        assert_eq!(env, ["performance", "off", "0.05 (2 CPUs)"]);
        let none = Noise::probe(Path::new("/no/sys"), Path::new("/no/loadavg"), 4);
        assert!(none.warnings().is_empty());
        assert_eq!(none.environment()[0].1, "unknown");
    }
}
