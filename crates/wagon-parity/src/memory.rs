//! What each engine is actually holding, once the corpus is in.
//!
//! The two engines pay for memory in different shapes, and the shape is the
//! thing worth knowing. Wagon keeps every document's source in RAM, so its
//! footprint tracks the corpus. OpenSearch keeps its document store on disk and
//! pre-allocates a heap instead, so its footprint is a configuration choice that
//! barely moves with the data. Which of them is cheaper therefore depends
//! entirely on how many documents there are -- and a benchmark that reports
//! neither leaves the reader to guess at the number that decides whether an
//! engine fits on the machine at all.
//!
//! # Why not resident set size
//!
//! On macOS, `ps -o rss` reports only pages that are resident *now*. The kernel
//! compresses idle anonymous memory, and a process holding 850 MB of documents
//! it has not touched for a few seconds reports 26 MB. That is not a small
//! error; it is wrong by thirty times, in the flattering direction, and it was
//! the first number this harness nearly recorded. `phys_footprint` counts the
//! compressed pages too, which is what the process actually costs the machine.
//!
//! On Linux `VmRSS` is read from `/proc`, where there is no such compression.

use serde::Serialize;
use std::process::Command;

/// What one engine was holding when it was sampled.
#[derive(Debug, Clone, Serialize)]
pub struct Footprint {
    /// Bytes, or `None` where the platform would not say.
    pub bytes: Option<u64>,
    /// Peak bytes, where the platform tracks one. Indexing costs far more than
    /// serving does, so the peak is what a machine has to survive.
    pub peak_bytes: Option<u64>,
    /// How it was obtained, so a surprising number can be checked.
    pub source: String,
}

impl Footprint {
    fn unknown(why: impl Into<String>) -> Footprint {
        Footprint {
            bytes: None,
            peak_bytes: None,
            source: why.into(),
        }
    }

    /// Human-readable, for the report.
    pub fn human(&self) -> String {
        match self.bytes {
            None => "unavailable".to_string(),
            Some(b) => match self.peak_bytes {
                Some(p) if p > b => format!("{} (peak {})", mib(b), mib(p)),
                _ => mib(b),
            },
        }
    }

    /// Bytes per document, which is the number that says whether an engine
    /// scales with the corpus or sits at a fixed size.
    pub fn per_doc(&self, docs: usize) -> Option<f64> {
        match (self.bytes, docs) {
            (Some(b), d) if d > 0 => Some(b as f64 / d as f64),
            _ => None,
        }
    }
}

fn mib(bytes: u64) -> String {
    let m = bytes as f64 / (1024.0 * 1024.0);
    if m >= 1024.0 {
        format!("{:.2} GiB", m / 1024.0)
    } else {
        format!("{m:.0} MiB")
    }
}

/// Sample a process this harness started.
pub fn process(pid: u32) -> Footprint {
    if cfg!(target_os = "macos") {
        macos_footprint(pid)
    } else {
        linux_rss(pid)
    }
}

/// `footprint(1)` counts compressed pages; `ps` does not. See the module docs.
fn macos_footprint(pid: u32) -> Footprint {
    let out = match Command::new("footprint")
        .arg("-p")
        .arg(pid.to_string())
        .output()
    {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).into_owned(),
        _ => return Footprint::unknown("footprint(1) did not run"),
    };
    let find = |key: &str| -> Option<u64> {
        out.lines()
            .find(|l| l.trim_start().starts_with(key))
            .and_then(|l| parse_size(l.split(':').nth(1)?))
    };
    Footprint {
        bytes: find("phys_footprint:"),
        peak_bytes: find("phys_footprint_peak:"),
        source: "footprint(1) phys_footprint".into(),
    }
}

/// `123 MB` or `1.09 GB`, as `footprint` writes them.
fn parse_size(s: &str) -> Option<u64> {
    let s = s.trim();
    let (num, unit) = s.split_once(' ')?;
    let n: f64 = num.trim().parse().ok()?;
    let scale = match unit.trim() {
        "B" => 1.0,
        "KB" => 1024.0,
        "MB" => 1024.0 * 1024.0,
        "GB" => 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    Some((n * scale) as u64)
}

fn linux_rss(pid: u32) -> Footprint {
    let status = match std::fs::read_to_string(format!("/proc/{pid}/status")) {
        Ok(s) => s,
        Err(e) => return Footprint::unknown(format!("/proc/{pid}/status: {e}")),
    };
    let kb = |key: &str| -> Option<u64> {
        status
            .lines()
            .find(|l| l.starts_with(key))
            .and_then(|l| l.split_whitespace().nth(1)?.parse::<u64>().ok())
            .map(|k| k * 1024)
    };
    Footprint {
        bytes: kb("VmRSS:"),
        peak_bytes: kb("VmHWM:"),
        source: "/proc/<pid>/status VmRSS".into(),
    }
}

/// Sample a Docker container, which is how OpenSearch runs here.
///
/// This is the container's whole working set, not the JVM's heap: the heap is a
/// setting, and what the machine has to find is everything the container
/// touches.
pub fn container(name: &str) -> Footprint {
    let out = Command::new("docker")
        .args(["stats", "--no-stream", "--format", "{{.MemUsage}}", name])
        .output();
    let text = match out {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        _ => return Footprint::unknown("docker stats did not run"),
    };
    // `1.516GiB / 8.719GiB`
    let used = text.split('/').next().unwrap_or("").trim();
    Footprint {
        bytes: parse_docker_size(used),
        peak_bytes: None,
        source: "docker stats MemUsage".into(),
    }
}

/// `1.516GiB`, `699.8MiB`, `512MB` -- Docker writes the unit against the number.
fn parse_docker_size(s: &str) -> Option<u64> {
    let cut = s.find(|c: char| c.is_alphabetic())?;
    let (num, unit) = s.split_at(cut);
    let n: f64 = num.trim().parse().ok()?;
    let scale = match unit.trim() {
        "B" => 1.0,
        "KiB" | "kB" | "KB" => 1024.0,
        "MiB" | "MB" => 1024.0 * 1024.0,
        "GiB" | "GB" => 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    Some((n * scale) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn footprint_sizes_are_read_as_written() {
        assert_eq!(parse_size(" 852 MB"), Some(852 * 1024 * 1024));
        assert_eq!(
            parse_size("1.09 GB"),
            Some((1.09 * 1024.0 * 1024.0 * 1024.0) as u64)
        );
        assert_eq!(parse_size("nonsense"), None);
    }

    #[test]
    fn docker_sizes_are_read_as_written() {
        assert_eq!(
            parse_docker_size("1.516GiB"),
            Some((1.516 * 1024.0 * 1024.0 * 1024.0) as u64)
        );
        assert_eq!(
            parse_docker_size("699.8MiB"),
            Some((699.8 * 1024.0 * 1024.0) as u64)
        );
        assert_eq!(parse_docker_size(""), None);
    }

    #[test]
    fn an_unavailable_sample_says_so_rather_than_reading_as_zero() {
        let f = Footprint::unknown("no");
        assert_eq!(f.human(), "unavailable");
        assert_eq!(f.per_doc(1000), None);
    }

    /// The peak is only worth printing when it is higher than the sample.
    #[test]
    fn the_peak_is_shown_only_when_it_adds_something() {
        let f = Footprint {
            bytes: Some(100 * 1024 * 1024),
            peak_bytes: Some(300 * 1024 * 1024),
            source: String::new(),
        };
        assert_eq!(f.human(), "100 MiB (peak 300 MiB)");
        let flat = Footprint {
            bytes: Some(100 * 1024 * 1024),
            peak_bytes: Some(100 * 1024 * 1024),
            source: String::new(),
        };
        assert_eq!(flat.human(), "100 MiB");
    }

    #[test]
    fn per_document_is_the_number_that_says_whether_it_scales() {
        let f = Footprint {
            bytes: Some(852 * 1024 * 1024),
            peak_bytes: None,
            source: String::new(),
        };
        let per = f.per_doc(500_000).expect("a rate");
        assert!(
            (per - 1786.0).abs() < 20.0,
            "about 1.75 KiB a document: {per}"
        );
    }
}
