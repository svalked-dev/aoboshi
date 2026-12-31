minimal `archinstall`-style tui installer for fedora written in rust.



```ascii
cargo build --release --target x86_64-unknown-linux-musl
               __               __    _ 
  ____ _____  / /_  ____  _____/ /_  (_)
 / __ `/ __ \/ __ \/ __ \/ ___/ __ \/ / 
/ /_/ / /_/ / /_/ / /_/ (__  ) / / / /  
\__,_/\____/_.___/\____/____/_/ /_/_/
```
## features

- zero anaconda/gtk/python bloat (~630 mb disk footprint, ~240 mb ram on boot)
- static-pie `musl` binary
- best-effort gpt partitioning (`btrfs` with `@`/`@home` zstd subvolumes or `ext4`) or manual `cfdisk`
- bootloader choice: `systemd-boot`, `grub`, `efistub`, `limine`
- kernel choice: `standard`, `cachyos` (copr), `longterm` (copr)
- init system choice: `systemd` or minimal posix `/sbin/init`
- coreutils choice: `gnu` or `uutils` (`rust-coreutils` + `rust-findutils`)
- profiles: `minimal`, `wayland`, `server` + custom extra packages
- json config export & preview

## build

```sh
cargo build --release --target x86_64-unknown-linux-musl
```

## usage

boot the live iso (auto-launches on `tty1`) or run directly as root:

```sh
./aoboshi
```

### controls

- `up`/`down` or `j`/`k` — navigate
- `enter` — edit field / toggle option
- `q` — quit

## license

mit
