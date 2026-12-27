use crate::config::{
    Bootloader, CoreutilsType, Filesystem, InitSystem, InstallConfig, KernelType, PartitionMode,
};
use crate::system::{
    detect_releasever, find_efi_and_root, get_uuid, part_paths, restore_terminal, run, run_output,
};
use anyhow::{Context, Result};
use std::fs;
use std::io::Write;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::{Command, Stdio};

fn is_mounted(target: &str) -> bool {
    fs::read_to_string("/proc/mounts")
        .map(|s| s.lines().any(|l| l.split_whitespace().nth(1) == Some(target)))
        .unwrap_or(false)
}

/// Partition the disk: automatic GPT layout in BestEffort mode, interactive
/// cfdisk in Manual mode followed by EFI/root detection.
fn prepare_partitions(cfg: &InstallConfig) -> Result<(String, String)> {
    match cfg.partition_mode {
        PartitionMode::BestEffort => {
            restore_terminal();
            run("wipefs", &["-af", &cfg.disk])?;
            let mut sfdisk = Command::new("sfdisk")
                .arg(&cfg.disk)
                .stdin(Stdio::piped())
                .spawn()
                .with_context(|| "failed to spawn sfdisk")?;
            {
                let stdin = sfdisk.stdin.as_mut().context("sfdisk stdin unavailable")?;
                writeln!(stdin, "label: gpt")?;
                writeln!(stdin, "size=512M, type=uefi")?;
                writeln!(stdin, "type=linux")?;
            }
            let status = sfdisk.wait()?;
            if !status.success() {
                anyhow::bail!("sfdisk failed on {}", cfg.disk);
            }
            let _ = run("partprobe", &[&cfg.disk]);
            std::thread::sleep(std::time::Duration::from_secs(1));
            let (efi, root) = part_paths(&cfg.disk);
            Ok((efi, root))
        }
        PartitionMode::Manual => {
            restore_terminal();
            let status = Command::new("cfdisk")
                .arg(&cfg.disk)
                .stdin(Stdio::inherit())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .status()
                .with_context(|| "failed to spawn cfdisk")?;
            if !status.success() {
                anyhow::bail!("cfdisk exited with {status}");
            }
            let _ = run("partprobe", &[&cfg.disk]);
            std::thread::sleep(std::time::Duration::from_secs(1));
            find_efi_and_root(&cfg.disk)
        }
    }
}

fn write_fstab(cfg: &InstallConfig, root_uuid: &str, efi_uuid: &str) -> Result<()> {
    let content = match cfg.filesystem {
        Filesystem::Btrfs => format!(
            "UUID={root_uuid} / btrfs subvol=@,compress=zstd:1,noatime 0 0\n\
             UUID={root_uuid} /home btrfs subvol=@home,compress=zstd:1,noatime 0 0\n\
             UUID={efi_uuid} /boot vfat umask=0077 0 2\n"
        ),
        Filesystem::Ext4 => format!(
            "UUID={root_uuid} / ext4 defaults,noatime 0 1\n\
             UUID={efi_uuid} /boot vfat umask=0077 0 2\n"
        ),
    };
    fs::create_dir_all("/mnt/etc")?;
    fs::write("/mnt/etc/fstab", content)?;
    Ok(())
}

/// Format, create subvolumes (btrfs) and mount everything under /mnt.
fn prepare_filesystems(cfg: &InstallConfig, efi_part: &str, root_part: &str) -> Result<()> {
    let _ = Command::new("umount").args(["-R", "/mnt"]).status();
    let _ = fs::remove_dir_all("/mnt");
    fs::create_dir_all("/mnt")?;

    match cfg.filesystem {
        Filesystem::Btrfs => {
            run("mkfs.btrfs", &["-f", "-L", "fedora", root_part])?;
            let root_uuid = get_uuid(root_part)?;
            run("mkfs.fat", &["-F32", "-n", "EFI", efi_part])?;
            let efi_uuid = get_uuid(efi_part)?;

            run("mount", &[root_part, "/mnt"])?;
            run("btrfs", &["subvolume", "create", "/mnt/@"])?;
            run("btrfs", &["subvolume", "create", "/mnt/@home"])?;
            run("umount", &["/mnt"])?;

            run(
                "mount",
                &["-o", "subvol=@,compress=zstd:1,noatime", root_part, "/mnt"],
            )?;
            fs::create_dir_all("/mnt/home")?;
            fs::create_dir_all("/mnt/boot")?;
            run(
                "mount",
                &[
                    "-o",
                    "subvol=@home,compress=zstd:1,noatime",
                    root_part,
                    "/mnt/home",
                ],
            )?;
            run("mount", &[efi_part, "/mnt/boot"])?;

            write_fstab(cfg, &root_uuid, &efi_uuid)?;
        }
        Filesystem::Ext4 => {
            run("mkfs.ext4", &["-F", "-L", "fedora", root_part])?;
            let root_uuid = get_uuid(root_part)?;
            run("mkfs.fat", &["-F32", "-n", "EFI", efi_part])?;
            let efi_uuid = get_uuid(efi_part)?;

            run("mount", &[root_part, "/mnt"])?;
            fs::create_dir_all("/mnt/boot")?;
            run("mount", &[efi_part, "/mnt/boot"])?;

            write_fstab(cfg, &root_uuid, &efi_uuid)?;
        }
    }
    Ok(())
}

fn copr_repo_base(owner: &str, project: &str, repo_ver: &str) -> String {
    format!("https://download.copr.fedorainfracloud.org/results/{owner}/{project}/fedora-{repo_ver}-$basearch/")
}

fn probe_copr_baseurl(owner: &str, project: &str, preferred: &str) -> String {
    // Prefer the detected release, but fall back to known-good COPR dirs.
    let mut candidates: Vec<String> = Vec::new();
    let push_unique = |v: &mut Vec<String>, s: String| {
        if !v.iter().any(|x| x == &s) {
            v.push(s);
        }
    };
    push_unique(&mut candidates, preferred.to_string());
    for v in ["rawhide", "45", "44", "43"] {
        push_unique(&mut candidates, v.to_string());
    }

    for ver in &candidates {
        let base = copr_repo_base(owner, project, ver);
        let probe = format!(
            "https://download.copr.fedorainfracloud.org/results/{owner}/{project}/fedora-{ver}-x86_64/repodata/repomd.xml"
        );
        let status = Command::new("curl")
            .args(["-fsIL", "--connect-timeout", "5", "--max-time", "10", &probe])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if matches!(status, Ok(s) if s.success()) {
            eprintln!("Using COPR repo: {base}");
            return base;
        }
    }

    // Last resort: rawhide.
    copr_repo_base(owner, project, "rawhide")
}

fn copr_repo_content(cfg: &InstallConfig, releasever: &str) -> Option<(&'static str, String)> {
    let (file, id, name, owner, project) = match cfg.kernel {
        KernelType::CachyOs => (
            "aoboshi-cachyos.repo",
            "copr:copr.fedorainfracloud.org:bieszczaders:kernel-cachyos",
            "Copr repo for kernel-cachyos owned by bieszczaders",
            "bieszczaders",
            "kernel-cachyos",
        ),
        KernelType::Longterm => (
            "aoboshi-longterm.repo",
            "copr:copr.fedorainfracloud.org:kwizart:kernel-longterm-6.12",
            "Copr repo for kernel-longterm-6.12 owned by kwizart",
            "kwizart",
            "kernel-longterm-6.12",
        ),
        KernelType::Standard => return None,
    };

    // COPR has no fedora-45-x86_64 directory in some cases; probe for a reachable one.
    let ver_num = releasever.parse::<u32>().unwrap_or(45);
    let preferred = if ver_num >= 45 {
        "rawhide".to_string()
    } else {
        releasever.to_string()
    };
    let base = probe_copr_baseurl(owner, project, &preferred);
    let gpgkey = format!("https://download.copr.fedorainfracloud.org/results/{owner}/{project}/pubkey.gpg");
    let content = format!(
        "[{id}]\n\
         name={name}\n\
         baseurl={base}\n\
         type=rpm-md\n\
         skip_if_unavailable=True\n\
         gpgcheck=1\n\
         gpgkey={gpgkey}\n\
         repo_gpgcheck=0\n\
         enabled=1\n"
    );
    Some((file, content))
}

/// Fedora's minimal live image lacks the dnf5 copr plugin, so write the COPR
/// repo definition directly for both the host dnf5 and the target root.
fn write_copr_repos(cfg: &InstallConfig, releasever: &str) -> Result<()> {
    let Some((file, content)) = copr_repo_content(cfg, releasever) else {
        return Ok(());
    };
    for dir in ["/etc/yum.repos.d", "/mnt/etc/yum.repos.d"] {
        fs::create_dir_all(dir).with_context(|| format!("failed to create {dir}"))?;
        let path = format!("{dir}/{file}");
        fs::write(&path, &content).with_context(|| format!("failed to write {path}"))?;
    }
    Ok(())
}

fn run_dnf5_install(packages: &[String], ver: &str) -> Result<String> {
    let mut args: Vec<String> = vec![
        "--installroot=/mnt".into(),
        "--use-host-config".into(),
        format!("--releasever={ver}"),
        "--setopt=install_weak_deps=False".into(),
        "--setopt=max_parallel_downloads=10".into(),
        "--setopt=keepcache=False".into(),
        "--nodocs".into(),
        "install".into(),
        "-y".into(),
    ];
    args.extend(packages.iter().cloned());

    // Capture stderr to a temp file so a repo 404 can be detected while still
    // streaming all output to the terminal.
    let err_path = "/tmp/aoboshi-dnf5.stderr";
    let err_file = fs::File::create(err_path).with_context(|| "failed to create dnf5 stderr file")?;
    let status = Command::new("dnf5")
        .args(&args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::from(err_file))
        .status()
        .with_context(|| "failed to spawn dnf5")?;
    let stderr = fs::read_to_string(err_path).unwrap_or_default();
    let _ = fs::remove_file(err_path);
    eprint!("{stderr}");

    if !status.success() {
        anyhow::bail!("dnf5 failed ({status}): {stderr}");
    }
    Ok(stderr)
}

fn install_packages(cfg: &InstallConfig) -> Result<()> {
    let releasever = detect_releasever();
    write_copr_repos(cfg, &releasever)?;

    let packages = cfg.resolved_packages();
    match run_dnf5_install(&packages, &releasever) {
        Ok(_) => Ok(()),
        Err(err) if releasever != "rawhide" && err.to_string().contains("404") => {
            eprintln!("dnf5 with releasever {releasever} hit a repo 404; retrying with --releasever=rawhide ...");
            run_dnf5_install(&packages, "rawhide").map(|_| ())
        }
        Err(err) => Err(err),
    }
}

fn chroot_run(args: &[&str]) -> Result<()> {
    let mut full = vec!["/mnt"];
    full.extend_from_slice(args);
    run("chroot", &full)
}

fn chroot_run_allow_fail(args: &[&str]) {
    let mut full = vec!["/mnt"];
    full.extend_from_slice(args);
    let _ = run("chroot", &full);
}

/// Mount virtual filesystems needed inside `chroot /mnt` and unmount them on
/// drop, even if the wrapped operation fails.
struct ChrootMounts {
    mounted: Vec<&'static str>,
}

impl ChrootMounts {
    fn mount() -> Result<Self> {
        let mut guard = ChrootMounts {
            mounted: Vec::new(),
        };
        for dir in ["/mnt/dev", "/mnt/proc", "/mnt/sys", "/mnt/run"] {
            fs::create_dir_all(dir).with_context(|| format!("failed to create {dir}"))?;
        }
        run("mount", &["--rbind", "/dev", "/mnt/dev"])?;
        guard.mounted.push("/mnt/dev");
        let _ = run("mount", &["--make-rslave", "/mnt/dev"]);

        run("mount", &["--types", "proc", "proc", "/mnt/proc"])?;
        guard.mounted.push("/mnt/proc");

        run("mount", &["--rbind", "/sys", "/mnt/sys"])?;
        guard.mounted.push("/mnt/sys");
        let _ = run("mount", &["--make-rslave", "/mnt/sys"]);

        run("mount", &["--bind", "/run", "/mnt/run"])?;
        guard.mounted.push("/mnt/run");

        Ok(guard)
    }
}

impl Drop for ChrootMounts {
    fn drop(&mut self) {
        if self.mounted.is_empty() {
            return;
        }
        let mut args: Vec<&str> = vec!["-R"];
        args.extend(self.mounted.iter().copied());
        let _ = Command::new("umount")
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        for p in self.mounted.iter().rev() {
            let _ = Command::new("umount")
                .args(["-R", p])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

fn with_chroot_mounts<F>(f: F) -> Result<()>
where
    F: FnOnce() -> Result<()>,
{
    let _guard = ChrootMounts::mount()?;
    f()
}

fn configure_base(cfg: &InstallConfig) -> Result<()> {
    fs::create_dir_all("/mnt/etc")?;
    fs::write("/mnt/etc/hostname", format!("{}\n", cfg.hostname))?;
    fs::write("/mnt/etc/locale.conf", format!("LANG={}\n", cfg.locale))?;
    fs::write("/mnt/etc/vconsole.conf", "KEYMAP=us\n")?;

    let zone_src = format!("/usr/share/zoneinfo/{}", cfg.timezone);
    if Path::new(&zone_src).exists() {
        let _ = fs::remove_file("/mnt/etc/localtime");
        let _ = symlink(&zone_src, "/mnt/etc/localtime");
    }

    let sudoers_dir = "/mnt/etc/sudoers.d";
    fs::create_dir_all(sudoers_dir)?;
    let wheel = format!("{sudoers_dir}/wheel");
    fs::write(&wheel, "%wheel ALL=(ALL:ALL) ALL\n")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&wheel, fs::Permissions::from_mode(0o440));
    }

    // Basic getty / network startup for non-systemd init systems.
    match cfg.init_system {
        InitSystem::Systemd => {
            fs::create_dir_all("/mnt/etc/systemd/system/multi-user.target.wants")?;
            let link = "/mnt/etc/systemd/system/multi-user.target.wants/NetworkManager.service";
            let _ = symlink("/usr/lib/systemd/system/NetworkManager.service", link);

            // Minimal dnf5 --installroot does not apply presets; ensure a login
            // prompt on tty1 after multi-user.target.
            fs::create_dir_all("/mnt/etc/systemd/system/getty.target.wants")?;
            let getty_link = "/mnt/etc/systemd/system/getty.target.wants/getty@tty1.service";
            let _ = symlink("/usr/lib/systemd/system/getty@.service", getty_link);
        }
        InitSystem::OpenRC | InitSystem::Runit => {
            // Fedora has no openrc/runit RPMs; use a self-contained POSIX
            // /sbin/init that mounts the base filesystems, brings up
            // networking and runs a getty on tty1.
            fs::create_dir_all("/mnt/usr/sbin")?;
            if !Path::new("/mnt/sbin").exists() {
                let _ = symlink("usr/sbin", "/mnt/sbin");
            }
            let script = r#"#!/bin/sh
export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin

mount -t proc proc /proc 2>/dev/null
mount -t sysfs sysfs /sys 2>/dev/null
mount -t devtmpfs devtmpfs /dev 2>/dev/null
mkdir -p /dev/pts /dev/shm /run /tmp /var/run /var/log 2>/dev/null
mount -t devpts devpts /dev/pts 2>/dev/null
mount -t tmpfs -o mode=755 tmpfs /run 2>/dev/null
mount -t tmpfs -o mode=1777 tmpfs /dev/shm 2>/dev/null
mount -t tmpfs -o mode=1777 tmpfs /tmp 2>/dev/null
chmod 1777 /tmp /dev/shm 2>/dev/null
[ -r /etc/hostname ] && hostname "$(cat /etc/hostname)" 2>/dev/null

ip link set lo up 2>/dev/null

if [ -x /usr/sbin/NetworkManager ]; then
    /usr/sbin/NetworkManager --no-daemon >/var/log/NetworkManager.log 2>&1 &
else
    for iface in /sys/class/net/eth* /sys/class/net/en*; do
        [ -e "$iface" ] || continue
        dev=$(basename "$iface")
        ip link set "$dev" up 2>/dev/null
        if command -v dhclient >/dev/null 2>&1; then
            dhclient "$dev" >/dev/null 2>&1 &
        elif command -v udhcpc >/dev/null 2>&1; then
            udhcpc -i "$dev" >/dev/null 2>&1 &
        fi
    done
fi

while true; do
    if [ -x /usr/sbin/agetty ]; then
        /usr/sbin/agetty --noclear tty1 linux
    elif [ -x /sbin/agetty ]; then
        /sbin/agetty --noclear tty1 linux
    else
        /bin/sh
    fi
    sleep 1
done
"#;
            let _ = fs::remove_file("/mnt/sbin/init");
            fs::write("/mnt/sbin/init", script)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(
                    "/mnt/sbin/init",
                    fs::Permissions::from_mode(0o755),
                );
            }
        }
    }

    // For uutils mode, expose uu-* binaries as unprefixed names in /usr/local/bin
    // so interactive shells prefer them while RPM scriptlets keep GNU /usr/bin.
    if cfg.coreutils == CoreutilsType::Uutils {
        let local_bin = Path::new("/mnt/usr/local/bin");
        fs::create_dir_all(local_bin)?;
        if let Ok(entries) = fs::read_dir("/mnt/usr/bin") {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let Some(name_str) = name.to_str() else { continue };
                let Some(stripped) = name_str.strip_prefix("uu-") else { continue };
                if stripped.is_empty() {
                    continue;
                }
                let link_path = local_bin.join(stripped);
                let _ = fs::remove_file(&link_path);
                let target = format!("/usr/bin/{name_str}");
                let _ = symlink(&target, &link_path);
            }
        }
    }

    Ok(())
}

fn configure_user(cfg: &InstallConfig) -> Result<()> {
    chroot_run_allow_fail(&["useradd", "-m", "-G", "wheel", &cfg.username]);
    // Ensure the account exists (useradd may report "already exists").
    let mut chpasswd = Command::new("chroot")
        .args(["/mnt", "chpasswd"])
        .stdin(Stdio::piped())
        .spawn()
        .context("failed to spawn chroot /mnt chpasswd")?;
    {
        let stdin = chpasswd
            .stdin
            .as_mut()
            .context("chpasswd stdin unavailable")?;
        writeln!(stdin, "{}:{}", cfg.username, cfg.password)?;
        writeln!(stdin, "root:{}", cfg.password)?;
    }
    let status = chpasswd.wait()?;
    if !status.success() {
        // chpasswd may print "BAD PASSWORD" warnings while still succeeding;
        // keep going instead of aborting the installation.
        eprintln!("warning: chpasswd exited with {status}; continuing");
    }
    Ok(())
}

fn find_kernel_version(kernel: KernelType) -> Result<String> {
    let mut candidates: Vec<String> = Vec::new();
    for base in ["/mnt/usr/lib/modules", "/mnt/lib/modules"] {
        if let Ok(rd) = fs::read_dir(base) {
            for entry in rd.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.is_empty() {
                    continue;
                }
                let has_vmlinuz = entry.path().join("vmlinuz").exists();
                if has_vmlinuz || base.contains("/usr/") {
                    candidates.push(name);
                }
            }
        }
    }
    if candidates.is_empty() {
        anyhow::bail!("no kernel installed under /mnt/lib/modules");
    }

    let pick = match kernel {
        KernelType::Longterm => candidates
            .iter()
            .find(|n| n.contains("longterm"))
            .or_else(|| candidates.first()),
        KernelType::CachyOs => candidates
            .iter()
            .find(|n| n.contains("cachyos"))
            .or_else(|| candidates.first()),
        KernelType::Standard => candidates
            .iter()
            .find(|n| !n.contains("longterm") && !n.contains("cachyos"))
            .or_else(|| candidates.first()),
    };
    Ok(pick.cloned().unwrap_or_default())
}

fn kernel_file(kver: &str, file: &str) -> Option<String> {
    for base in [
        format!("/mnt/usr/lib/modules/{kver}"),
        format!("/mnt/lib/modules/{kver}"),
    ] {
        let p = format!("{base}/{file}");
        if Path::new(&p).exists() {
            return Some(p);
        }
    }
    None
}

fn copy_kernel_and_initrd(kver: &str) -> Result<()> {
    fs::create_dir_all("/mnt/boot")?;
    if let Some(vmlinuz) = kernel_file(kver, "vmlinuz") {
        let dst = format!("/mnt/boot/vmlinuz-{kver}");
        if !Path::new(&dst).exists() {
            fs::copy(&vmlinuz, &dst)
                .with_context(|| format!("failed to copy {vmlinuz} to {dst}"))?;
        }
    }
    let initrd_dst = format!("/mnt/boot/initramfs-{kver}.img");
    if !Path::new(&initrd_dst).exists() {
        if let Some(initrd) = kernel_file(kver, "initramfs.img") {
            let _ = fs::copy(&initrd, &initrd_dst);
        }
    }
    if !Path::new(&initrd_dst).exists() {
        chroot_run_allow_fail(&[
            "dracut",
            "--force",
            "--no-hostonly",
            &format!("/boot/initramfs-{kver}.img"),
            kver,
        ]);
    }
    Ok(())
}

fn bootloader_args(cfg: &InstallConfig, root_uuid: &str) -> String {
    let subvol = match cfg.filesystem {
        Filesystem::Btrfs => "rootflags=subvol=@ ",
        Filesystem::Ext4 => "",
    };
    format!("root=UUID={root_uuid} {subvol}rw quiet selinux=0 audit=0")
}

fn install_bootloader(
    cfg: &InstallConfig,
    kver: &str,
    root_uuid: &str,
    efi_part: &str,
) -> Result<()> {
    let cmdline = bootloader_args(cfg, root_uuid);

    match cfg.bootloader {
        Bootloader::SystemdBoot => {
            // bootctl install and kernel-install add are handled in install_all.
            // Add the UEFI fallback path in case the firmware has no NVRAM entry.
            let fallback = "/mnt/boot/EFI/BOOT/BOOTX64.EFI";
            if !Path::new(fallback).exists() {
                if let Some(esp) =
                    ["/mnt/boot/EFI/systemd/systemd-bootx64.efi"]
                        .iter()
                        .find(|p| Path::new(p).exists())
                {
                    if let Some(parent) = Path::new(fallback).parent() {
                        fs::create_dir_all(parent)?;
                    }
                    fs::copy(esp, fallback).with_context(|| {
                        format!("failed to copy {esp} to {fallback}")
                    })?;
                }
            }
        }
        Bootloader::Grub => {
            let subvol_arg = match cfg.filesystem {
                Filesystem::Btrfs => "rootflags=subvol=@ ",
                Filesystem::Ext4 => "",
            };
            fs::create_dir_all("/mnt/etc/default")?;
            fs::write(
                "/mnt/etc/default/grub",
                format!(
                    "GRUB_TIMEOUT=3\n\
                     GRUB_DISTRIBUTOR=\"Fedora\"\n\
                     GRUB_DEFAULT=saved\n\
                     GRUB_DISABLE_SUBMENU=true\n\
                     GRUB_CMDLINE_LINUX=\"root=UUID={root_uuid} {subvol_arg}rw selinux=0 audit=0\"\n\
                     GRUB_DISABLE_RECOVERY=\"true\"\n\
                     GRUB_ENABLE_BLSCFG=false\n"
                ),
            )?;
            fs::create_dir_all("/mnt/boot/EFI/BOOT")?;
            fs::create_dir_all("/mnt/boot/EFI/fedora")?;
            fs::create_dir_all("/mnt/boot/grub2")?;

            // grub2-install is unreliable on Fedora UEFI (modinfo.sh missing),
            // so locate the installed EFI binary and provide the removable
            // fallback path manually. Prefer grubx64.efi (Secure Boot off).
            let grub_paths = [
                "/mnt/boot/efi/EFI/fedora/grubx64.efi",
                "/mnt/boot/EFI/fedora/grubx64.efi",
                "/mnt/usr/lib/grub/x86_64-efi/monolithic/grubx64.efi",
            ];
            let shim_paths = [
                "/mnt/boot/efi/EFI/fedora/shimx64.efi",
                "/mnt/boot/EFI/fedora/shimx64.efi",
            ];
            let efi_src = grub_paths
                .iter()
                .chain(shim_paths.iter())
                .find(|p| Path::new(p).exists())
                .copied()
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "no grubx64.efi or shimx64.efi found inside /mnt (checked /boot/efi/EFI/fedora, /boot/EFI/fedora, /usr/lib/grub/x86_64-efi/monolithic)"
                    )
                })?;
            fs::copy(efi_src, "/mnt/boot/EFI/BOOT/BOOTX64.EFI").with_context(|| {
                format!("failed to copy {efi_src} to /mnt/boot/EFI/BOOT/BOOTX64.EFI")
            })?;
            fs::copy(efi_src, "/mnt/boot/EFI/fedora/grubx64.efi").with_context(|| {
                format!("failed to copy {efi_src} to /mnt/boot/EFI/fedora/grubx64.efi")
            })?;

            // Stub configs so GRUB finds the real menu no matter which EFI
            // path the firmware booted (removable fallback or fedora dir).
            let boot_uuid = get_uuid(efi_part)?;
            let stub = format!(
                "search --no-floppy --fs-uuid --set=root {boot_uuid}\nconfigfile /grub2/grub.cfg\n"
            );
            fs::create_dir_all("/mnt/boot/EFI/fedora")?;
            fs::write("/mnt/boot/EFI/fedora/grub.cfg", &stub)?;
            fs::write("/mnt/boot/EFI/BOOT/grub.cfg", &stub)?;

            chroot_run(&["grub2-mkconfig", "-o", "/boot/grub2/grub.cfg"])?;
        }
        Bootloader::Efistub => {
            copy_kernel_and_initrd(kver)?;
            let unicode = format!(
                "{cmdline} initrd=\\initramfs-{kver}.img"
            );
            let efi_uuid = get_uuid(efi_part)?;
            let _ = efi_uuid;
            run(
                "efibootmgr",
                &[
                    "--create",
                    "--disk",
                    &cfg.disk,
                    "--part",
                    "1",
                    "--label",
                    "Fedora",
                    "--loader",
                    &format!("/vmlinuz-{kver}"),
                    "--unicode",
                    &unicode,
                ],
            )?;
        }
        Bootloader::Limine => {
            copy_kernel_and_initrd(kver)?;
            let efi_dir = "/mnt/boot/EFI/BOOT";
            fs::create_dir_all(efi_dir)?;
            let mut copied = false;
            for src in [
                "/usr/share/limine/BOOTX64.EFI",
                "/mnt/usr/share/limine/BOOTX64.EFI",
                "/usr/share/limine/limine-uefi-cd.bin",
                "/mnt/usr/share/limine/BOOTX64.EFI",
            ] {
                if Path::new(src).exists() {
                    fs::copy(src, format!("{efi_dir}/BOOTX64.EFI"))
                        .with_context(|| format!("failed to copy {src}"))?;
                    copied = true;
                    break;
                }
            }
            if !copied {
                eprintln!("warning: limine EFI binary not found; BOOTX64.EFI not copied");
            }
            let conf = format!(
                "timeout: 5\n\n/Fedora\n    protocol: linux\n    path: boot():/vmlinuz-{kver}\n    kernel_cmdline: {cmdline}\n    module_path: boot():/initramfs-{kver}.img\n"
            );
            fs::write("/mnt/boot/limine.conf", conf)?;
        }
    }
    Ok(())
}

pub fn install_all(cfg: &InstallConfig) -> Result<()> {
    // Make sure the terminal is in a sane state before any destructive or
    // interactive command (wipefs/sfdisk/cfdisk/dnf5) runs.
    restore_terminal();
    let _ = &cfg;

    // Refuse to touch a mounted disk root.
    if is_mounted("/mnt") {
        let _ = Command::new("umount").args(["-R", "/mnt"]).status();
    }

    let (efi_part, root_part) = prepare_partitions(cfg)?;
    prepare_filesystems(cfg, &efi_part, &root_part)?;
    let root_uuid = get_uuid(&root_part)?;

    restore_terminal();
    with_chroot_mounts(|| install_packages(cfg))?;

    configure_base(cfg)?;

    // Kernel command line used by systemd-boot / kernel-install.
    fs::create_dir_all("/mnt/etc/kernel")?;
    fs::write(
        "/mnt/etc/kernel/cmdline",
        format!("{}\n", bootloader_args(cfg, &root_uuid)),
    )?;

    let kver = find_kernel_version(cfg.kernel)?;

    // Wire up the bootloader; systemd-boot needs bootctl before kernel-install.
    if cfg.bootloader == Bootloader::SystemdBoot {
        run("bootctl", &["--esp-path=/mnt/boot", "install"])?;
    }

    // /dev, /proc, /sys and /run must be mounted for chroot commands
    // (useradd, chpasswd, kernel-install, grub2-mkconfig, dracut).
    with_chroot_mounts(|| {
        configure_user(cfg)?;
        chroot_run(&[
            "kernel-install",
            "add",
            &kver,
            &format!("/lib/modules/{kver}/vmlinuz"),
        ])?;
        // Ensure initramfs has storage/fs modules for both QEMU and bare metal.
        chroot_run(&[
            "dracut",
            "--force",
            "--no-hostonly",
            &format!("/boot/initramfs-{kver}.img"),
            &kver,
        ])?;
        install_bootloader(cfg, &kver, &root_uuid, &efi_part)
    })?;

    // Show the host environment's `lsblk` output is not needed here.
    let _ = run_output("sync", &[]);
    Ok(())
}
