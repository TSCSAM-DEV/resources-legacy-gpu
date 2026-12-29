<div align="center">

[![Telegram](https://img.shields.io/badge/TELEGRAM-@TSCSAM-2CA5E0?style=for-the-badge&logo=telegram&logoColor=white)](https://t.me/TSCSAM)
[![YouTube](https://img.shields.io/badge/YOUTUBE-@TSCSAM-FF0000?style=for-the-badge&logo=youtube&logoColor=white)](https://www.youtube.com/@TSCSAM)
[![Instagram](https://img.shields.io/badge/INSTAGRAM-@TSCSAM.DEV-E4405F?style=for-the-badge&logo=instagram&logoColor=white)](https://www.instagram.com/tscsam.dev)
[![Website](https://img.shields.io/badge/WEBSITE-DIGITKEY.ONLINE-0B7285?style=for-the-badge&logo=googlechrome&logoColor=white)](https://digitkey.online)

⭐ اگر این پروژه به کارتان آمد، با یک ستاره در گیت‌هاب و انتشار آن در حد توانتان از ما حمایت کنید. برای آموزش، پشتیبانی فارسی و اطلاع از نسخه‌های تازه، ما را در تلگرام و یوتیوب دنبال کنید.

</div>

---

# Resources – Legacy GPU edition

Resources is a monitor for your system resources and processes, written in Rust using GTK 4 and
libadwaita. It shows the usage and details of your CPU, memory, GPUs, network interfaces, drives
and batteries, and lists your running apps and processes.

This is the **Legacy GPU edition** (`resources-legacy-gpu`), a fork of
[Resources 1.6.0](https://github.com/nokyan/resources) by [nokyan](https://github.com/nokyan).
It exists for two reasons:

- The newest releases of Resources need a newer libadwaita than Ubuntu 24.04 has. This fork
  builds and runs there.
- Not every GPU reports everything through the interfaces Resources uses. NVIDIA GPUs that are
  stuck on a legacy driver branch, for example, answered "N/A" for almost all of their sensors.
  This fork reads each sensor of each GPU from wherever that GPU is able to report it, and shows
  "N/A" only when nothing can.

![Apps View](data/resources/screenshots/1.png?raw=true "Apps View")
![GPU View](data/resources/screenshots/5.png?raw=true "GPU View")

## Installing

Download the package for your CPU from [Releases](../../releases) and install it with `apt`,
which takes care of the dependencies:

```sh
sudo apt install ./resources-legacy-gpu_1.6.0+legacygpu1_amd64.deb
```

Packages are built for `amd64` and `arm64` on Ubuntu 24.04. They install the `resources`
command and conflict with other packages that provide it.

### Which systems it works on

The package needs the libraries listed below. Whether a distribution can install it is only a
question of how new its copies of those libraries are:

| System                        | Installs? | Why                                                                             |
| ----------------------------- | --------- | -------------------------------------------------------------------------------- |
| Ubuntu 24.04 LTS              | yes       | built and tested on this release                                                |
| Ubuntu 25.04, 25.10, 26.04    | yes       | newer libraries than 24.04 (taken from the archive's package lists, not tested)  |
| Ubuntu 22.04 LTS and older    | no        | libadwaita 1.1 and GTK 4.6 are older than the required 1.5 and 4.10              |
| Debian 12 (bookworm)          | no        | libadwaita 1.2 and GTK 4.8 are too old                                           |
| Debian 13 (trixie)            | yes       | libadwaita 1.7 and GTK 4.18 (taken from Debian's package lists, not tested)      |
| Linux Mint 22.x               | yes       | same package base as Ubuntu 24.04                                               |
| Linux Mint 21.x and older     | no        | same package base as Ubuntu 22.04                                               |
| Fedora, Arch, openSUSE        | not with this package | `.deb` packages are for Debian-based systems; build from source there |

Two things are independent of the distribution:

- **GPU support** is decided per card, not per system. NVIDIA GPUs on a current driver are read
  through NVML; NVIDIA GPUs on a legacy driver branch (Fermi on 390.xx, for example) fall back
  to NV-CONTROL for whatever NVML doesn't report; AMD, Radeon and Intel GPUs are read through
  sysfs. A card that can't report something shows "N/A" for it.
- **NV-CONTROL only exists in X11 sessions.** On a legacy NVIDIA GPU under Wayland, usage,
  clock speeds and the video engine fall back to sysfs or "N/A". NVIDIA dropped its legacy X
  driver for Wayland long ago, so those GPUs are normally used in X11 sessions anyway.

Requirements for the sensors: an NVIDIA driver with its NVML library (`nvidia-smi` works) for
NVIDIA GPUs, `hwdata` for device names, `dmidecode` for memory details. The last two are
installed together with the package and are only needed for optional details.

Every release also ships a `SHA256SUMS` file:

```sh
sha256sum --ignore-missing -c SHA256SUMS
```

Start Resources from your app launcher or by typing `resources` in a terminal.

If you have an older copy of Resources in `~/.local/bin` or `~/.local/opt`, remove it first. Its
launcher is found before `/usr/bin/resources`, so the launcher icon would keep starting the old
copy.

## What is different from Resources 1.6.0

### Sensors of NVIDIA GPUs on legacy drivers

NVIDIA GPUs are read through NVML, the library `nvidia-smi` uses. On GPUs that are stuck on a
legacy driver branch (Fermi on 390.xx, for example) NVML answers most queries with "not
supported", even though the driver has the numbers: they are available through its NV-CONTROL
extension, which is what `nvidia-settings` shows.

For every sensor of an NVIDIA GPU the sources are tried in this order, and the first one that
returns a value is used: **NVML**, then **NV-CONTROL**, then **sysfs and hwmon**. Which interface
answered is written to the log once per GPU and sensor:

```
GPU 0000:01:00.0: usage is read from NV-CONTROL
GPU 0000:01:00.0: total VRAM is read from NVML
GPU 0000:01:00.0: power usage is reported by neither NVML, NV-CONTROL nor sysfs, it will be shown as N/A
```

The NV-CONTROL client speaks the X11 protocol directly, so it needs neither `libXNVCtrl` nor a
build-time dependency on X11. Because NV-CONTROL is an X11 extension, it is only available in
X11 sessions; under Wayland these sensors fall back to sysfs or "N/A". Systems without NVIDIA
GPUs never connect to the X server for this.

### NVML is found on regular installations

Resources looked for `libnvidia-ml.so`, a name that only exists in Flatpak runtimes and
development setups. Distributions ship the library as `libnvidia-ml.so.1`, so on a regular
installation NVML never loaded and NVIDIA GPUs had no data at all. Both names are tried now.

### No made-up values

A GPU without a video encoder used to be shown as encoding at exactly 0 %, and the per-process
GPU columns showed 0 % for every process on GPUs that don't report usage per process. Every
value now knows whether it could be determined, and if it couldn't, "N/A" is shown.

| Sensor                   | NVIDIA, current driver | NVIDIA, legacy driver          | AMD / Radeon                           | Intel                       | Other   |
| ------------------------ | ---------------------- | ------------------------------ | -------------------------------------- | --------------------------- | ------- |
| Name                     | NVML                   | NVML                           | amdgpu.ids, DRM                        | DRM                         | DRM     |
| GPU usage                | NVML                   | NV-CONTROL                     | sysfs and processes                    | sysfs and processes         | sysfs   |
| Video encoder / decoder  | NVML, two graphs       | NV-CONTROL, one shared graph   | processes, two graphs (one on VCN 4+)  | processes, one shared graph | N/A     |
| Video memory             | NVML                   | NVML, else NV-CONTROL          | sysfs                                  | sysfs                       | sysfs   |
| GPU and memory frequency | NVML                   | NV-CONTROL                     | hwmon                                  | sysfs and hwmon             | hwmon   |
| Temperature              | NVML                   | NVML, else NV-CONTROL          | hwmon                                  | hwmon                       | hwmon   |
| Power usage and limits   | NVML, else hwmon       | hwmon if the driver exposes it | hwmon                                  | hwmon                       | hwmon   |

Whatever a column of this table doesn't list for your GPU is shown as "N/A". GPUs with a single
shared video engine (Intel GPUs, AMD GPUs with VCN 4 or newer and NVIDIA GPUs on legacy drivers)
get one combined *Video Encoder/Decoder Usage* graph instead of two separate ones, because there
is no way to tell the two apart on them.

### Other fixes

- Don't crash when the system clock is turned back between two samples.
- Video cards with two-digit numbers are found.
- The PCI ID database is also looked up where Debian puts it.
- The power cap is no longer read from the power usage sensor as a fallback.

## Troubleshooting

Run Resources from a terminal to see where every value comes from:

```sh
RUST_LOG=debug resources 2>&1 | grep -i "gpu\|nvml\|nv-control"
```

- **An NVIDIA GPU shows "N/A" for everything**: is the driver loaded (`nvidia-smi`), and is NVML
  installed (`ldconfig -p | grep nvidia-ml`)? Without NVML, the name comes from the PCI ID
  database and only the sensors that NV-CONTROL or sysfs provide are shown.
- **Usage and clock speeds are "N/A" on a legacy NVIDIA GPU**: NV-CONTROL needs an X11 session.
  Check with `echo $XDG_SESSION_TYPE` and with `nvidia-settings -q GPUUtilization`.
- **Per-process GPU columns are "N/A"**: the driver of this GPU doesn't report usage per process.
  Legacy NVIDIA drivers don't, and nobody else can measure it for them.
- **Power usage is "N/A"**: the GPU has no power sensor. `nvidia-smi` and `sensors` will tell you
  the same.

## Building the package yourself

On Ubuntu 24.04, whose default Rust is too old for this project:

```sh
sudo apt install build-essential debhelper meson ninja-build pkg-config libglib2.0-dev \
    libgtk-4-dev libadwaita-1-dev gettext desktop-file-utils appstream rustc-1.85 cargo-1.85
export PATH="/usr/lib/rust-1.85/bin:$PATH"
dpkg-buildpackage -us -uc -b
sudo apt install ../resources-legacy-gpu_*.deb
```

On distributions whose `rustc` is 1.85 or newer, install `rustc` and `cargo` instead of the
versioned packages. 1.85 is the version this fork is built and tested with; Resources declares
1.80 as its minimum, but older compilers haven’t been tried here. Building downloads the Rust
crates from crates.io.

## Building without packaging

```sh
meson setup build --prefix=/usr -Dprofile=default
ninja -C build
sudo meson install -C build
```

## Tests

```sh
cargo test --manifest-path lib/process_data/Cargo.toml
cargo test
```

Two tests are skipped by default because they read the machine they run on: the NV-CONTROL
client and every GPU that is found. Run them with:

```sh
cargo test -- --ignored --nocapture
```

## Releases

Pushing a tag named `v<version>` builds the `amd64` and `arm64` packages on GitHub Actions and
publishes them together with `SHA256SUMS`. The version is set in `meson.build`, `Cargo.toml` and
`debian/changelog`, which have to agree with each other:

```sh
git tag v1.6.0+legacygpu1
git push origin v1.6.0+legacygpu1
```

Every push to `main` and every pull request builds the packages too, without publishing them.

## License and credits

Resources is licensed under `GPL-3.0-or-later`, and so is this fork. It is based on the work of
[nokyan](https://github.com/nokyan) and the [contributors of Resources](https://github.com/nokyan/resources/graphs/contributors).
The NV-CONTROL wire format implemented in `src/utils/gpu/nvctrl.rs` is documented by NVIDIA's
[nvidia-settings](https://github.com/NVIDIA/nvidia-settings), whose headers are MIT licensed.

Resources follows the [GNOME Code of Conduct](CODE_OF_CONDUCT.md).
