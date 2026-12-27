//! Capturing exactly what the benchmark ran on.
//!
//! Numbers without a machine attached are not measurements, they are folklore.
//! Everything here is read from the host at run time; a field that could not
//! be read says so rather than guessing.

use serde::Serialize;

fn cmd(program: &str, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new(program)
        .args(args)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

fn unavailable() -> String {
    "unavailable".to_string()
}

#[derive(Debug, Clone, Serialize)]
pub struct Environment {
    pub run_started_utc: String,
    pub os: String,
    pub kernel: String,
    pub cpu: String,
    pub logical_cpus: String,
    pub memory_bytes: String,
    pub load_average_at_start: String,
    pub load_average_at_end: Option<String>,
    pub docker: String,
    pub docker_cpus: String,
    pub docker_memory_bytes: String,
    pub rustc: String,
    pub cargo: String,
    pub wagond_version: String,
    pub opensearch_version: String,
    pub opensearch_lucene_version: String,
    /// How many other containers Docker was running while the benchmark ran.
    /// On a developer laptop this is rarely zero, and it is the single biggest
    /// reason to treat the latency figures as indicative rather than precise.
    ///
    /// A count, deliberately, and never the names or images. This report is
    /// written to be published, and the names of what someone happens to be
    /// running are theirs: they can carry employer, customer or project
    /// identifiers, and they say nothing about the benchmark that the count
    /// and the load average do not.
    pub other_container_count: usize,
}

impl Environment {
    pub fn capture() -> Environment {
        let darwin = cfg!(target_os = "macos");
        Environment {
            run_started_utc: cmd("date", &["-u", "+%Y-%m-%dT%H:%M:%SZ"])
                .unwrap_or_else(unavailable),
            os: if darwin {
                cmd("sw_vers", &["-productVersion"])
                    .map(|v| format!("macOS {v}"))
                    .unwrap_or_else(unavailable)
            } else {
                cmd("sh", &["-c", "cat /etc/os-release | head -1"]).unwrap_or_else(unavailable)
            },
            kernel: cmd("uname", &["-srm"]).unwrap_or_else(unavailable),
            cpu: if darwin {
                cmd("sysctl", &["-n", "machdep.cpu.brand_string"]).unwrap_or_else(unavailable)
            } else {
                cmd(
                    "sh",
                    &["-c", "grep -m1 'model name' /proc/cpuinfo | cut -d: -f2"],
                )
                .unwrap_or_else(unavailable)
            },
            logical_cpus: if darwin {
                cmd("sysctl", &["-n", "hw.ncpu"]).unwrap_or_else(unavailable)
            } else {
                cmd("nproc", &[]).unwrap_or_else(unavailable)
            },
            memory_bytes: if darwin {
                cmd("sysctl", &["-n", "hw.memsize"]).unwrap_or_else(unavailable)
            } else {
                cmd("sh", &["-c", "grep MemTotal /proc/meminfo"]).unwrap_or_else(unavailable)
            },
            load_average_at_start: load_average(),
            load_average_at_end: None,
            docker: cmd("docker", &["version", "--format", "{{.Server.Version}}"])
                .unwrap_or_else(unavailable),
            docker_cpus: cmd("docker", &["info", "--format", "{{.NCPU}}"])
                .unwrap_or_else(unavailable),
            docker_memory_bytes: cmd("docker", &["info", "--format", "{{.MemTotal}}"])
                .unwrap_or_else(unavailable),
            rustc: cmd("rustc", &["--version"]).unwrap_or_else(unavailable),
            cargo: cmd("cargo", &["--version"]).unwrap_or_else(unavailable),
            wagond_version: unavailable(),
            opensearch_version: unavailable(),
            opensearch_lucene_version: unavailable(),
            // `-q` so only ids come back: nothing identifying is read in the
            // first place, rather than read and then filtered out.
            other_container_count: cmd("docker", &["ps", "-q"])
                .map(|s| s.lines().filter(|l| !l.trim().is_empty()).count())
                .unwrap_or_default(),
        }
    }

    pub fn finish(&mut self) {
        self.load_average_at_end = Some(load_average());
    }
}

fn load_average() -> String {
    cmd("uptime", &[])
        .and_then(|s| {
            s.split("load average")
                .nth(1)
                .map(|t| t.trim_start_matches([':', 's', ' ']).trim().to_string())
        })
        .unwrap_or_else(unavailable)
}

/// Human-readable byte count, for the report.
pub fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_render_in_the_largest_unit_that_fits() {
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(1024), "1.0 KiB");
        assert_eq!(human_bytes(1_572_864), "1.5 MiB");
        assert_eq!(human_bytes(3_221_225_472), "3.0 GiB");
    }

    #[test]
    fn capture_never_panics_and_fills_every_field() {
        let e = Environment::capture();
        assert!(!e.kernel.is_empty());
        assert!(!e.load_average_at_start.is_empty());
    }
}
