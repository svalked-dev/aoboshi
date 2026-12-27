mod config;
mod install;
mod system;

use anyhow::Result;
use config::{
    Bootloader, CoreutilsType, Filesystem, InitSystem, InstallConfig, KernelType, PartitionMode,
    Profile,
};
use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind},
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use ratatui::{
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap},
    Terminal,
};
use std::fs;
use std::io;

const FIELD_DISK: usize = 0;
const FIELD_PARTITION_MODE: usize = 1;
const FIELD_FS: usize = 2;
const FIELD_BOOTLOADER: usize = 3;
const FIELD_KERNEL: usize = 4;
const FIELD_INIT: usize = 5;
const FIELD_PROFILE: usize = 6;
const FIELD_COREUTILS: usize = 7;
const FIELD_HOSTNAME: usize = 8;
const FIELD_TIMEZONE: usize = 9;
const FIELD_LOCALE: usize = 10;
const FIELD_USERNAME: usize = 11;
const FIELD_PASSWORD: usize = 12;
const FIELD_EXTRA: usize = 13;
const FIELD_SAVE: usize = 14;
const FIELD_INSTALL: usize = 15;
const FIELD_QUIT: usize = 16;
const FIELD_COUNT: usize = 17;

// Keep the pinned dependency linked even though the TUI implements its own
// input widgets.
#[allow(dead_code)]
fn dialoguer_available() -> bool {
    let _ = std::any::type_name::<dialoguer::Confirm<'_>>();
    true
}

#[derive(Clone)]
struct Choice {
    label: String,
    value: String,
}

enum Overlay {
    None,
    Input { field: usize, buf: String },
    Select {
        field: usize,
        title: String,
        options: Vec<Choice>,
        idx: usize,
    },
}

fn choice(label: &str, value: &str) -> Choice {
    Choice {
        label: label.to_string(),
        value: value.to_string(),
    }
}

fn left_items(cfg: &InstallConfig) -> Vec<String> {
    vec![
        format!("Disk             : {}", cfg.disk),
        format!("Partition Mode   : {}", cfg.partition_mode),
        format!("Filesystem       : {}", cfg.filesystem),
        format!("Bootloader       : {}", cfg.bootloader),
        format!("Kernel           : {}", cfg.kernel),
        format!("Init System      : {}", cfg.init_system),
        format!("Profile          : {}", cfg.profile),
        format!("Coreutils        : {}", cfg.coreutils),
        format!("Hostname         : {}", cfg.hostname),
        format!("Timezone         : {}", cfg.timezone),
        format!("Locale           : {}", cfg.locale),
        format!("Username         : {}", cfg.username),
        format!(
            "Password         : {}",
            if cfg.password.is_empty() { "<not set>" } else { "********" }
        ),
        format!("Extra packages   : {}", cfg.extra_packages.join(" ")),
        "Save config JSON".to_string(),
        "Install".to_string(),
        "Quit".to_string(),
    ]
}

fn summary_text(cfg: &InstallConfig, field: usize) -> String {
    match field {
        FIELD_DISK => {
            let mut s = String::from("Select a disk (live from `lsblk`; disks are never typed manually).\n\n");
            s.push_str(&system::lsblk_text());
            s.push_str(&format!("\n\nSelected disk: {}", cfg.disk));
            s
        }
        FIELD_PARTITION_MODE => {
            let desc = match cfg.partition_mode {
                PartitionMode::BestEffort => {
                    "BestEffort: wipes the disk and creates a GPT layout with a 512M EFI System Partition + Linux root partition."
                }
                PartitionMode::Manual => {
                    "Manual: runs `cfdisk` interactively. Afterwards the EFI System Partition and root partition are detected from lsblk."
                }
            };
            format!("{desc}\n\n{}", system::lsblk_text())
        }
        FIELD_BOOTLOADER => {
            let detail = match cfg.bootloader {
                Bootloader::SystemdBoot => {
                    "systemd-boot\n  bootctl --esp-path=/mnt/boot install\n  chroot /mnt kernel-install add <kver> /lib/modules/<kver>/vmlinuz"
                }
                Bootloader::Grub => {
                    "grub\n  packages: grub2-efi-x64, grub2-tools, shim-x64\n  grub2-install --target=x86_64-efi --efi-directory=/boot --removable\n  grub2-mkconfig -o /boot/grub2/grub.cfg"
                }
                Bootloader::Efistub => {
                    "efistub\n  efibootmgr --create --disk <disk> --part 1 --label \"Fedora\"\n    --loader /vmlinuz-<ver>\n    --unicode \"root=UUID=<uuid> [rootflags=subvol=@] rw quiet selinux=0 initrd=\\initramfs-<ver>.img\""
                }
                Bootloader::Limine => {
                    "limine\n  copy limine EFI -> /boot/EFI/BOOT/BOOTX64.EFI\n  write /boot/limine.conf entry with vmlinuz + initramfs"
                }
            };
            format!(
                "Bootloader: {}\n\n{detail}\n\nKernel cmdline:\n  root=UUID=<root_uuid> {}rw quiet selinux=0",
                cfg.bootloader,
                if cfg.filesystem == Filesystem::Btrfs {
                    "rootflags=subvol=@ "
                } else {
                    ""
                }
            )
        }
        FIELD_KERNEL => {
            let copr = match cfg.kernel.copr_repo() {
                Some(r) => format!("COPR: {r}"),
                None => "COPR: (Fedora official repositories)".to_string(),
            };
            format!(
                "Kernel type: {}\n{copr}\nRPM packages: {}\nModule dir prefix: {}\n\nInstalled via dnf5 --installroot=/mnt --use-host-config\n  --releasever={} (fallback: rawhide)\n  --setopt=install_weak_deps=False\n  --setopt=max_parallel_downloads=10\n  --setopt=keepcache=False --nodocs install -y",
                cfg.kernel,
                cfg.kernel.packages().join(", "),
                cfg.kernel.module_prefix(),
                system::detect_releasever(),
            )
        }
        FIELD_INIT => {
            let detail = match cfg.init_system {
                InitSystem::Systemd => {
                    "systemd (default)\n  packages: systemd, systemd-udev\n  enables NetworkManager.service in multi-user.target.wants"
                }
                InitSystem::OpenRC => {
                    "openrc mode (minimal, experimental)\n  no openrc RPM is passed to dnf5\n  custom /sbin/init shell script (mounts /proc,/sys,/dev,/run, starts NetworkManager/DHCP + agetty tty1)"
                }
                InitSystem::Runit => {
                    "runit mode (minimal, experimental)\n  no runit RPM is passed to dnf5\n  custom /sbin/init shell script (mounts /proc,/sys,/dev,/run, starts NetworkManager/DHCP + agetty tty1)"
                }
            };
            format!(
                "Init system: {}\nRPM packages: {}\n\n{detail}",
                cfg.init_system,
                cfg.init_system.packages().join(", ")
            )
        }
        FIELD_COREUTILS | FIELD_PROFILE | FIELD_EXTRA => {
            let pkgs = cfg.resolved_packages();
            let core = cfg.coreutils.packages().join(", ");
            let mut s = format!(
                "Coreutils: {}\nCoreutils packages: {}\nProfile: {}\nExtra packages: {}\nResolved RPM packages ({}):\n\n",
                cfg.coreutils,
                core,
                cfg.profile,
                if cfg.extra_packages.is_empty() {
                    "(none)".to_string()
                } else {
                    cfg.extra_packages.join(" ")
                },
                pkgs.len()
            );
            for (i, p) in pkgs.iter().enumerate() {
                s.push_str(&format!("{:>2}. {}\n", i + 1, p));
            }
            s
        }
        _ => serde_json::to_string_pretty(cfg).unwrap_or_default(),
    }
}

fn right_title(field: usize) -> &'static str {
    match field {
        FIELD_DISK => " Disk — lsblk ",
        FIELD_PARTITION_MODE => " Partition Mode — lsblk ",
        FIELD_FS => " Filesystem — config ",
        FIELD_BOOTLOADER => " Bootloader — technical summary ",
        FIELD_KERNEL => " Kernel — technical summary ",
        FIELD_INIT => " Init System — technical summary ",
        FIELD_PROFILE => " Profile — resolved packages ",
        FIELD_COREUTILS => " Coreutils — resolved packages ",
        FIELD_HOSTNAME | FIELD_TIMEZONE | FIELD_LOCALE | FIELD_USERNAME | FIELD_PASSWORD => {
            " Config preview "
        }
        FIELD_EXTRA => " Extra packages — resolved packages ",
        FIELD_SAVE | FIELD_INSTALL => " Config JSON preview ",
        _ => " aoboshi ",
    }
}

fn enum_options(field: usize, cfg: &InstallConfig) -> Option<(&'static str, Vec<Choice>, usize)> {
    match field {
        FIELD_PARTITION_MODE => {
            let opts = vec![
                choice("best_effort — auto GPT (512M EFI + root)", "best_effort"),
                choice("manual — interactive cfdisk", "manual"),
            ];
            let cur = if cfg.partition_mode == PartitionMode::BestEffort { 0 } else { 1 };
            Some(("Select partition mode", opts, cur))
        }
        FIELD_FS => {
            let opts = vec![
                choice("btrfs — subvolumes @/@home, compress=zstd:1,noatime", "btrfs"),
                choice("ext4 — defaults,noatime", "ext4"),
            ];
            let cur = if cfg.filesystem == Filesystem::Btrfs { 0 } else { 1 };
            Some(("Select filesystem", opts, cur))
        }
        FIELD_BOOTLOADER => {
            let opts = vec![
                choice("systemd-boot", "systemd-boot"),
                choice("grub", "grub"),
                choice("efistub", "efistub"),
                choice("limine", "limine"),
            ];
            let cur = match cfg.bootloader {
                Bootloader::SystemdBoot => 0,
                Bootloader::Grub => 1,
                Bootloader::Efistub => 2,
                Bootloader::Limine => 3,
            };
            Some(("Select bootloader", opts, cur))
        }
        FIELD_KERNEL => {
            let opts = vec![
                choice("standard — Fedora kernel-core / kernel-modules", "standard"),
                choice("longterm — COPR kwizart/kernel-longterm-6.12", "longterm"),
                choice("cachyos — COPR bieszczaders/kernel-cachyos", "cachyos"),
            ];
            let cur = match cfg.kernel {
                KernelType::Standard => 0,
                KernelType::Longterm => 1,
                KernelType::CachyOs => 2,
            };
            Some(("Select kernel", opts, cur))
        }
        FIELD_INIT => {
            let opts = vec![
                choice("systemd — default", "systemd"),
                choice("openrc — minimal experimental", "openrc"),
                choice("runit — minimal experimental", "runit"),
            ];
            let cur = match cfg.init_system {
                InitSystem::Systemd => 0,
                InitSystem::OpenRC => 1,
                InitSystem::Runit => 2,
            };
            Some(("Select init system", opts, cur))
        }
        FIELD_PROFILE => {
            let opts = vec![
                choice("minimal", "minimal"),
                choice("wayland", "wayland"),
                choice("server", "server"),
            ];
            let cur = match cfg.profile {
                Profile::Minimal => 0,
                Profile::Wayland => 1,
                Profile::Server => 2,
            };
            Some(("Select profile", opts, cur))
        }
        FIELD_COREUTILS => {
            let opts = vec![
                choice("GNU — coreutils, findutils, diffutils", "gnu"),
                choice("uutils (Rust) — uutils-coreutils + GNU coreutils/findutils, uu-* symlinks in /usr/local/bin", "uutils"),
            ];
            let cur = if cfg.coreutils == CoreutilsType::Gnu { 0 } else { 1 };
            Some(("Select coreutils", opts, cur))
        }
        _ => None,
    }
}

fn apply_enum(cfg: &mut InstallConfig, field: usize, value: &str) {
    match field {
        FIELD_PARTITION_MODE => {
            cfg.partition_mode = match value {
                "manual" => PartitionMode::Manual,
                _ => PartitionMode::BestEffort,
            }
        }
        FIELD_FS => {
            cfg.filesystem = match value {
                "ext4" => Filesystem::Ext4,
                _ => Filesystem::Btrfs,
            }
        }
        FIELD_BOOTLOADER => {
            cfg.bootloader = match value {
                "grub" => Bootloader::Grub,
                "efistub" => Bootloader::Efistub,
                "limine" => Bootloader::Limine,
                _ => Bootloader::SystemdBoot,
            }
        }
        FIELD_KERNEL => {
            cfg.kernel = match value {
                "longterm" => KernelType::Longterm,
                "cachyos" => KernelType::CachyOs,
                _ => KernelType::Standard,
            }
        }
        FIELD_INIT => {
            cfg.init_system = match value {
                "openrc" => InitSystem::OpenRC,
                "runit" => InitSystem::Runit,
                _ => InitSystem::Systemd,
            }
        }
        FIELD_PROFILE => {
            cfg.profile = match value {
                "wayland" => Profile::Wayland,
                "server" => Profile::Server,
                _ => Profile::Minimal,
            }
        }
        FIELD_COREUTILS => {
            cfg.coreutils = match value {
                "uutils" => CoreutilsType::Uutils,
                _ => CoreutilsType::Gnu,
            }
        }
        _ => {}
    }
}

fn centered_rect(percent_x: u16, percent_y: u16, area: Rect) -> Rect {
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(area);
    let horizontal = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(vertical[1]);
    horizontal[1]
}

fn main() -> Result<()> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, crossterm::cursor::Hide)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let mut cfg = InstallConfig::default();
    let mut list_state = ListState::default();
    list_state.select(Some(0));
    let mut overlay = Overlay::None;
    let mut status_msg = String::from(
        "Arrows/jk: navigate | Enter: edit/select/toggle | q: quit",
    );
    let mut do_install = false;

    loop {
        let items = left_items(&cfg);
        let selected = list_state.selected().unwrap_or(0);

        terminal.draw(|f| {
            let outer = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Min(3), Constraint::Length(3)])
                .split(f.area());
            let cols = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
                .split(outer[0]);

            let list = List::new(
                items
                    .iter()
                    .map(|i| ListItem::new(i.as_str()))
                    .collect::<Vec<_>>(),
            )
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(" aoboshi — minimal Fedora installer "),
            )
            .highlight_style(
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )
            .highlight_symbol("▶ ");
            f.render_stateful_widget(list, cols[0], &mut list_state);

            let right_text = summary_text(&cfg, selected);
            let right = Paragraph::new(right_text)
                .block(Block::default().borders(Borders::ALL).title(right_title(selected)))
                .wrap(Wrap { trim: false });
            f.render_widget(right, cols[1]);

            let bottom_text = match &overlay {
                Overlay::Input { field, buf } => {
                    let shown = if *field == FIELD_PASSWORD {
                        "*".repeat(buf.chars().count())
                    } else {
                        buf.clone()
                    };
                    format!("Input (Enter=OK, Esc=Cancel): {shown}_")
                }
                _ => status_msg.clone(),
            };
            let bottom = Paragraph::new(bottom_text)
                .block(Block::default().borders(Borders::ALL).title(" status "))
                .wrap(Wrap { trim: false });
            f.render_widget(bottom, outer[1]);

            if let Overlay::Select {
                title,
                options,
                idx,
                ..
            } = &overlay
            {
                let height = (options.len() as u16 + 2).min(20);
                let width_pct = 70u16;
                let area = centered_rect(width_pct, ((height * 100) / f.area().height.max(1)).max(10), f.area());
                f.render_widget(Clear, area);
                let popup_items: Vec<ListItem> = options
                    .iter()
                    .map(|c| ListItem::new(Line::from(Span::raw(c.label.clone()))))
                    .collect();
                let mut st = ListState::default();
                st.select(Some(*idx));
                let popup = List::new(popup_items)
                    .block(
                        Block::default()
                            .borders(Borders::ALL)
                            .title(format!(" {title} ")),
                    )
                    .highlight_style(
                        Style::default()
                            .fg(Color::Black)
                            .bg(Color::Cyan)
                            .add_modifier(Modifier::BOLD),
                    )
                    .highlight_symbol("▶ ");
                f.render_stateful_widget(popup, area, &mut st);
            }
        })?;

        let key = match event::read()? {
            Event::Key(k) if k.kind == KeyEventKind::Press => k,
            _ => continue,
        };

        match &mut overlay {
            Overlay::Input { field, buf } => {
                let field = *field;
                match key.code {
                    KeyCode::Enter => {
                        let val = buf.trim().to_string();
                        match field {
                            FIELD_HOSTNAME => {
                                if !val.is_empty() {
                                    cfg.hostname = val;
                                    status_msg = "Hostname updated".into();
                                }
                            }
                            FIELD_TIMEZONE => {
                                if !val.is_empty() {
                                    cfg.timezone = val;
                                    status_msg = "Timezone updated".into();
                                }
                            }
                            FIELD_LOCALE => {
                                if !val.is_empty() {
                                    cfg.locale = val;
                                    status_msg = "Locale updated".into();
                                }
                            }
                            FIELD_USERNAME => {
                                if !val.is_empty() {
                                    cfg.username = val;
                                    status_msg = "Username updated".into();
                                }
                            }
                            FIELD_PASSWORD => {
                                if !val.is_empty() {
                                    cfg.password = val;
                                    status_msg = "Password set".into();
                                }
                            }
                            FIELD_EXTRA => {
                                cfg.extra_packages = val
                                    .split_whitespace()
                                    .map(String::from)
                                    .collect::<Vec<_>>();
                                status_msg = "Extra packages updated".into();
                            }
                            _ => {}
                        }
                        overlay = Overlay::None;
                    }
                    KeyCode::Esc => overlay = Overlay::None,
                    KeyCode::Backspace => {
                        buf.pop();
                    }
                    KeyCode::Char(c) => buf.push(c),
                    _ => {}
                }
                continue;
            }
            Overlay::Select {
                field,
                options,
                idx,
                ..
            } => {
                let field = *field;
                match key.code {
                    KeyCode::Esc => overlay = Overlay::None,
                    KeyCode::Up | KeyCode::Char('k') => {
                        if *idx == 0 {
                            *idx = options.len().saturating_sub(1);
                        } else {
                            *idx -= 1;
                        }
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        *idx = (*idx + 1) % options.len().max(1);
                    }
                    KeyCode::Enter => {
                        if let Some(opt) = options.get(*idx) {
                            if field == FIELD_DISK {
                                cfg.disk = opt.value.clone();
                            } else {
                                apply_enum(&mut cfg, field, &opt.value);
                            }
                        }
                        overlay = Overlay::None;
                        status_msg = "Selection updated".into();
                    }
                    _ => {}
                }
                continue;
            }
            Overlay::None => {}
        }

        let idx = list_state.selected().unwrap_or(0);
        match key.code {
            KeyCode::Char('q') => break,
            KeyCode::Down | KeyCode::Char('j') => {
                list_state.select(Some((idx + 1) % FIELD_COUNT));
            }
            KeyCode::Up | KeyCode::Char('k') => {
                list_state.select(Some(if idx == 0 { FIELD_COUNT - 1 } else { idx - 1 }));
            }
            KeyCode::Enter => match idx {
                FIELD_DISK => {
                    let disks = system::list_disks();
                    if disks.is_empty() {
                        status_msg = "No disks found via lsblk".into();
                    } else {
                        let options: Vec<Choice> = disks
                            .iter()
                            .map(|d| choice(&d.label(), &d.path))
                            .collect();
                        let cur = disks
                            .iter()
                            .position(|d| d.path == cfg.disk)
                            .unwrap_or(0);
                        overlay = Overlay::Select {
                            field: FIELD_DISK,
                            title: "Select disk (lsblk)".into(),
                            options,
                            idx: cur,
                        };
                    }
                }
                FIELD_PARTITION_MODE | FIELD_FS | FIELD_BOOTLOADER | FIELD_KERNEL
                | FIELD_INIT | FIELD_PROFILE | FIELD_COREUTILS => {
                    if let Some((title, options, cur)) = enum_options(idx, &cfg) {
                        overlay = Overlay::Select {
                            field: idx,
                            title: title.into(),
                            options,
                            idx: cur,
                        };
                    }
                }
                FIELD_HOSTNAME => {
                    overlay = Overlay::Input {
                        field: FIELD_HOSTNAME,
                        buf: cfg.hostname.clone(),
                    };
                }
                FIELD_TIMEZONE => {
                    overlay = Overlay::Input {
                        field: FIELD_TIMEZONE,
                        buf: cfg.timezone.clone(),
                    };
                }
                FIELD_LOCALE => {
                    overlay = Overlay::Input {
                        field: FIELD_LOCALE,
                        buf: cfg.locale.clone(),
                    };
                }
                FIELD_USERNAME => {
                    overlay = Overlay::Input {
                        field: FIELD_USERNAME,
                        buf: cfg.username.clone(),
                    };
                }
                FIELD_PASSWORD => {
                    overlay = Overlay::Input {
                        field: FIELD_PASSWORD,
                        buf: String::new(),
                    };
                }
                FIELD_EXTRA => {
                    overlay = Overlay::Input {
                        field: FIELD_EXTRA,
                        buf: cfg.extra_packages.join(" "),
                    };
                }
                FIELD_SAVE => match fs::write(
                    "aoboshi-config.json",
                    serde_json::to_string_pretty(&cfg)?,
                ) {
                    Ok(()) => status_msg = "Saved config to aoboshi-config.json".into(),
                    Err(e) => status_msg = format!("Save failed: {e}"),
                },
                FIELD_INSTALL => {
                    if cfg.disk.trim().is_empty() {
                        status_msg = "Error: select a disk first".into();
                    } else if cfg.password.is_empty() {
                        status_msg = "Error: set password first".into();
                    } else if !std::path::Path::new("/mnt").exists() {
                        // /mnt should exist on any live system; create best effort.
                        let _ = fs::create_dir_all("/mnt");
                        do_install = true;
                        break;
                    } else {
                        do_install = true;
                        break;
                    }
                }
                FIELD_QUIT => break,
                _ => {}
            },
            _ => {}
        }
    }

    // Leave the TUI before running the installer.
    let _ = disable_raw_mode();
    let _ = execute!(terminal.backend_mut(), LeaveAlternateScreen, crossterm::cursor::Show);
    let _ = terminal.show_cursor();

    if do_install {
        println!("Starting installation to {} ...", cfg.disk);
        match install::install_all(&cfg) {
            Ok(()) => {
                let _ = fs::write(
                    "aoboshi-config.json",
                    serde_json::to_string_pretty(&cfg)?,
                );
                println!("Installation complete!");
            }
            Err(e) => {
                eprintln!("Installation failed: {e:#}");
                std::process::exit(1);
            }
        }
    }
    Ok(())
}
