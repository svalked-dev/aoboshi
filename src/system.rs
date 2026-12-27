use anyhow::{Context, Result};
use crossterm::{
    cursor::Show,
    execute,
    terminal::{LeaveAlternateScreen, disable_raw_mode},
};
use serde_json::Value;
use std::fs;
use std::io::{self, Write};
use std::process::{Command, Stdio};

/// Run a command inheriting stdio, logging the invocation.
pub fn run(cmd: &str, args: &[&str]) -> Result<()> {
    let _ = io::stdout().flush();
    let _ = io::stderr().flush();
    let status = Command::new(cmd)
        .args(args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .with_context(|| format!("failed to spawn {cmd}"))?;
    if !status.success() {
        anyhow::bail!("command failed ({status}): {cmd} {}", args.join(" "));
    }
    Ok(())
}

pub fn run_output(cmd: &str, args: &[&str]) -> Result<String> {
    let out = Command::new(cmd)
        .args(args)
        .output()
        .with_context(|| format!("failed to spawn {cmd}"))?;
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub fn get_uuid(part: &str) -> Result<String> {
    let out = Command::new("blkid")
        .args(["-s", "UUID", "-o", "value", part])
        .output()
        .with_context(|| format!("blkid failed for {part}"))?;
    let uuid = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if uuid.is_empty() {
        let fallback = run_output("blkid", &[part])?;
        anyhow::bail!("could not determine UUID for {part}: {}", fallback.trim());
    }
    Ok(uuid)
}

pub fn part_path(disk: &str, index: usize) -> String {
    if disk.contains("nvme") || disk.contains("mmcblk") || disk.contains("loop") {
        format!("{disk}p{index}")
    } else {
        format!("{disk}{index}")
    }
}

pub fn part_paths(disk: &str) -> (String, String) {
    (part_path(disk, 1), part_path(disk, 2))
}

/// Restore the normal terminal before shelling out to destructive or
/// interactive tools (cfdisk, sfdisk, dnf5, ...).
pub fn restore_terminal() {
    let _ = disable_raw_mode();
    let mut out = io::stdout();
    let _ = execute!(out, LeaveAlternateScreen, Show);
}

pub fn detect_releasever() -> String {
    for path in ["/etc/os-release", "/mnt/etc/os-release"] {
        if let Ok(text) = fs::read_to_string(path) {
            for line in text.lines() {
                if let Some(rest) = line.strip_prefix("VERSION_ID=") {
                    let v = rest.trim().trim_matches('"').trim_matches('\'').to_string();
                    if !v.is_empty() {
                        return v;
                    }
                }
            }
        }
    }
    // Default to the Fedora 45 release targeted by this installer.
    "45".to_string()
}

#[derive(Debug, Clone)]
pub struct DiskInfo {
    pub path: String,
    pub size: String,
    pub model: String,
    pub tran: String,
}

impl DiskInfo {
    pub fn label(&self) -> String {
        let mut s = format!("{}  ({})", self.path, self.size);
        let model = self.model.trim();
        if !model.is_empty() {
            s.push_str(&format!("  {}", model));
        }
        if !self.tran.is_empty() {
            s.push_str(&format!(" [{}]", self.tran));
        }
        s
    }
}

pub fn list_disks() -> Vec<DiskInfo> {
    let out = match run_output(
        "lsblk",
        &["-dn", "-J", "-o", "NAME,SIZE,MODEL,TYPE,RM,TRAN"],
    ) {
        Ok(o) => o,
        Err(_) => return Vec::new(),
    };
    let json: Value = match serde_json::from_str(&out) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let mut disks = Vec::new();
    if let Some(rows) = json.get("blockdevices").and_then(|v| v.as_array()) {
        for row in rows {
            let typ = row.get("type").and_then(|v| v.as_str()).unwrap_or("");
            let rm = row.get("rm").and_then(|v| v.as_bool()).unwrap_or(false);
            if typ != "disk" || rm {
                continue;
            }
            let name = row.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
            if name.is_empty() {
                continue;
            }
            disks.push(DiskInfo {
                path: format!("/dev/{name}"),
                size: row.get("size").and_then(|v| v.as_str()).unwrap_or("?").to_string(),
                model: row.get("model").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                tran: row.get("tran").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            });
        }
    }
    disks
}

pub fn lsblk_text() -> String {
    let out = Command::new("lsblk")
        .args(["-o", "NAME,SIZE,FSTYPE,MOUNTPOINTS,MODEL"])
        .output();
    match out {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).into_owned(),
        Ok(o) => String::from_utf8_lossy(&o.stderr).into_owned(),
        Err(e) => format!("lsblk unavailable: {e}"),
    }
}

#[derive(Debug, Clone)]
pub struct PartInfo {
    pub path: String,
    pub fstype: String,
    pub size: u64,
    pub label: String,
    pub parttypename: String,
}

fn parse_size(s: &str) -> u64 {
    // lsblk -b gives bytes; this is a fallback for human sizes.
    let s = s.trim();
    let num: String = s.chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
    let val: f64 = num.parse().unwrap_or(0.0);
    let unit = s[num.len()..].trim().to_ascii_uppercase();
    let mult = match unit.as_str() {
        "K" | "KB" => 1e3,
        "M" | "MB" => 1e6,
        "G" | "GB" => 1e9,
        "T" | "TB" => 1e12,
        _ => 1.0,
    };
    (val * mult) as u64
}

pub fn list_partitions(disk: &str) -> Vec<PartInfo> {
    let out = match run_output(
        "lsblk",
        &["-J", "-b", "-o", "NAME,FSTYPE,SIZE,LABEL,PARTTYPENAME,TYPE", disk],
    ) {
        Ok(o) => o,
        Err(_) => return Vec::new(),
    };
    let json: Value = match serde_json::from_str(&out) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let mut parts = Vec::new();
    if let Some(rows) = json.get("blockdevices").and_then(|v| v.as_array()) {
        for row in rows {
            if let Some(children) = row.get("children").and_then(|v| v.as_array()) {
                for ch in children {
                    let name = ch.get("name").and_then(|v| v.as_str()).unwrap_or("");
                    if name.is_empty() {
                        continue;
                    }
                    let size = ch
                        .get("size")
                        .and_then(|v| v.as_u64())
                        .or_else(|| ch.get("size").and_then(|v| v.as_str()).map(parse_size))
                        .unwrap_or(0);
                    parts.push(PartInfo {
                        path: format!("/dev/{name}"),
                        fstype: ch.get("fstype").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                        size,
                        label: ch.get("label").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                        parttypename: ch
                            .get("parttypename")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                    });
                }
            }
        }
    }
    parts
}

fn is_efi(p: &PartInfo) -> bool {
    matches!(p.fstype.as_str(), "vfat" | "fat" | "fat16" | "fat32")
        || p.parttypename.to_ascii_lowercase().contains("efi")
        || p.label.eq_ignore_ascii_case("EFI")
}

/// Detect the EFI partition and root partition on `disk` after manual
/// partitioning with cfdisk.
pub fn find_efi_and_root(disk: &str) -> Result<(String, String)> {
    let parts = list_partitions(disk);
    if parts.is_empty() {
        anyhow::bail!("no partitions found on {disk}");
    }
    let efi = parts.iter().find(|p| is_efi(p)).cloned();
    let root = parts
        .iter()
        .filter(|p| !is_efi(p))
        .max_by_key(|p| p.size)
        .cloned();

    let efi = match efi {
        Some(p) => p.path,
        None => anyhow::bail!("could not detect an EFI System Partition on {disk}"),
    };
    let root = match root {
        Some(p) => p.path,
        None => anyhow::bail!("could not detect a root partition on {disk}"),
    };
    Ok((efi, root))
}
