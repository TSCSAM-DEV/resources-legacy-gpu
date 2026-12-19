use anyhow::{bail, Context, Result};
use config::LIBEXECDIR;
use log::{debug, error, info};
use process_data::{pci_slot::PciSlot, GpuUsageStats, Niceness, ProcessData};
use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    io::{Read, Write},
    process::{ChildStdin, ChildStdout, Command, Stdio},
    sync::{LazyLock, Mutex},
};
use strum_macros::Display;

use gtk::{
    gio::{Icon, ThemedIcon},
    glib::GString,
};

use crate::config;

use super::{
    boot_time, FiniteOr, FLATPAK_APP_PATH, FLATPAK_SPAWN, IS_FLATPAK, NUM_CPUS, TICK_RATE,
};

static OTHER_PROCESS: LazyLock<Mutex<(ChildStdin, ChildStdout)>> = LazyLock::new(|| {
    let proxy_path = if *IS_FLATPAK {
        format!(
            "{}/libexec/resources/resources-processes",
            FLATPAK_APP_PATH.as_str()
        )
    } else {
        format!("{LIBEXECDIR}/resources-processes")
    };

    let child = if *IS_FLATPAK {
        debug!("Spawning resources-processes in Flatpak mode ({proxy_path})");
        Command::new(FLATPAK_SPAWN)
            .args(["--host", proxy_path.as_str()])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    } else {
        debug!("Spawning resources-processes in native mode ({proxy_path})");
        Command::new(proxy_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    };

    let stdin = child.stdin.unwrap();
    let stdout = child.stdout.unwrap();

    Mutex::new((stdin, stdout))
});

/// Represents a process that can be found within procfs.
#[derive(Debug, Clone, PartialEq)]
pub struct Process {
    pub data: ProcessData,
    pub executable_path: String,
    pub executable_name: String,
    pub icon: Icon,
    pub cpu_time_last: u64,
    pub timestamp_last: u64,
    pub read_bytes_last: Option<u64>,
    pub write_bytes_last: Option<u64>,
    pub gpu_usage_stats_last: BTreeMap<PciSlot, GpuUsageStats>,
}

// TODO: Better name?
#[derive(Debug, Clone, Copy, PartialEq, Eq, Display)]
pub enum ProcessAction {
    TERM,
    STOP,
    KILL,
    CONT,
}

/// A GPU engine whose load is attributed to the processes using the GPU.
#[derive(Debug, Clone, Copy)]
pub enum GpuEngine {
    Graphics,
    Encoder,
    Decoder,
}

impl GpuEngine {
    /// Whether a GPU reports this engine at all. GPUs without a video encoder never report
    /// `Encoder`, for example, and GPUs on a legacy NVIDIA driver branch don't report any of
    /// their engines.
    #[must_use]
    pub fn is_reported(self, stats: &GpuUsageStats) -> bool {
        match self {
            Self::Graphics => stats.gfx_reported,
            Self::Encoder => stats.enc_reported,
            Self::Decoder => stats.dec_reported,
        }
    }

    /// The fraction of the time between `timestamp_last` and `timestamp` during which a process
    /// has kept this engine of its GPU busy, or `None` if the GPU doesn't report the engine.
    ///
    /// NVIDIA reports percentages, every other driver reports the time the engine was busy.
    pub fn fraction(
        self,
        stats: &GpuUsageStats,
        old_stats: Option<&GpuUsageStats>,
        timestamp: u64,
        timestamp_last: u64,
    ) -> Option<f32> {
        let old_stats = old_stats?;

        if !self.is_reported(stats) {
            return None;
        }

        let value = match self {
            Self::Graphics => stats.gfx,
            Self::Encoder => stats.enc,
            Self::Decoder => stats.dec,
        };
        let old_value = match self {
            Self::Graphics => old_stats.gfx,
            Self::Encoder => old_stats.enc,
            Self::Decoder => old_stats.dec,
        };

        Some(if stats.nvidia {
            value as f32 / 100.0
        } else if old_value == 0 {
            0.0
        } else {
            ((value.saturating_sub(old_value) as f32)
                / (timestamp.saturating_sub(timestamp_last) as f32).finite_or_default())
                / 1_000_000.0
        })
    }
}

/// Adds up the engine loads of processes. Processes whose GPUs don't report the engine are left
/// out; the sum is NaN if all of the processes are like that. No processes at all means 0, like
/// for a process that doesn't use any GPU.
#[must_use]
pub fn sum_fractions(fractions: impl Iterator<Item = f32>) -> f32 {
    let mut sum = 0.0;
    let mut any_process = false;
    let mut any_reported = false;

    for fraction in fractions {
        any_process = true;

        if fraction.is_finite() {
            sum += fraction;
            any_reported = true;
        }
    }

    if any_process && !any_reported {
        f32::NAN
    } else {
        sum
    }
}

impl Process {
    /// Returns a `Vec` containing all currently running processes.
    ///
    /// # Errors
    ///
    /// Will return `Err` if there are problems traversing and
    /// parsing procfs
    pub fn all_data() -> Result<Vec<ProcessData>> {
        let output = {
            let mut process = OTHER_PROCESS.lock().unwrap();
            let _ = process.0.write_all(&[b'\n']);
            let _ = process.0.flush();

            let mut len_bytes = [0_u8; (usize::BITS / 8) as usize];

            process.1.read_exact(&mut len_bytes)?;

            let len = usize::from_le_bytes(len_bytes);

            let mut output_bytes = vec![0; len];
            process.1.read_exact(&mut output_bytes)?;

            output_bytes
        };

        Ok(rmp_serde::from_slice(&output)?)
    }

    pub fn from_process_data(process_data: ProcessData) -> Self {
        let executable_path = process_data
            .commandline
            .split('\0')
            .nth(0)
            .and_then(|nul_split| nul_split.split(" --").nth(0)) // chromium (and thus everything based on it) doesn't use \0 as delimiter
            .unwrap_or(&process_data.commandline)
            .to_string();

        let executable_name = executable_path
            .split('/')
            .nth_back(0)
            .unwrap_or(&process_data.commandline)
            .to_string();

        let read_bytes_last = if process_data.read_bytes.is_some() {
            Some(0)
        } else {
            None
        };

        let write_bytes_last = if process_data.write_bytes.is_some() {
            Some(0)
        } else {
            None
        };

        Self {
            executable_path,
            executable_name,
            data: process_data,
            icon: ThemedIcon::new("generic-process").into(),
            cpu_time_last: 0,
            timestamp_last: 0,
            read_bytes_last,
            write_bytes_last,
            gpu_usage_stats_last: Default::default(),
        }
    }

    /// Tries to run a command unprivileged and then privileged if permissions were missing
    fn maybe_pkexec_command<S: AsRef<OsStr>, I: IntoIterator<Item = S>>(
        command: S,
        args: I,
    ) -> Result<i32> {
        let args = args
            .into_iter()
            .map(|s| s.as_ref().to_os_string())
            .collect::<Vec<_>>();

        let status_code = if *IS_FLATPAK {
            debug!(
                "Executing command: {} --host {} {}",
                FLATPAK_SPAWN,
                command.as_ref().to_string_lossy(),
                args.join(&OsString::from(" ")).to_string_lossy()
            );

            Command::new(FLATPAK_SPAWN)
                .arg("--host")
                .arg(command.as_ref())
                .args(args.clone())
                .output()?
                .status
                .code()
                .context("no status code?")?
        } else {
            debug!(
                "Executing command: {} {}",
                command.as_ref().to_string_lossy(),
                args.join(&OsString::from(" ")).to_string_lossy()
            );

            Command::new(command.as_ref())
                .args(args.clone())
                .output()?
                .status
                .code()
                .context("no status code?")?
        };

        if status_code == libc::EPERM || status_code == libc::EACCES {
            let pkexec_status_code = if *IS_FLATPAK {
                debug!(
                    "Received EPERM, executing command: {} --host pkexec --disable-internal-agent {} {}", 
                    FLATPAK_SPAWN,
                    command.as_ref().to_string_lossy(),
                    args.join(&OsString::from(" ")).to_string_lossy()
                );
                Command::new(FLATPAK_SPAWN)
                    .args(["--host", "pkexec", "--disable-internal-agent"])
                    .arg(command)
                    .args(args)
                    .output()?
                    .status
                    .code()
                    .context("no status code?")?
            } else {
                debug!(
                    "Received EPERM or EACCES, executing command: pkexec --disable-internal-agent {} {}", 
                    command.as_ref().to_string_lossy(),
                    args.join(&OsString::from(" ")).to_string_lossy()
                );
                Command::new("pkexec")
                    .arg("--disable-internal-agent")
                    .arg(command)
                    .args(args)
                    .output()?
                    .status
                    .code()
                    .context("no status code?")?
            };

            Ok(pkexec_status_code)
        } else {
            Ok(status_code)
        }
    }

    pub fn adjust<I: IntoIterator<Item = bool>>(
        &self,
        niceness: Niceness,
        affinity: I,
    ) -> Result<()> {
        let adjust_path = if *IS_FLATPAK {
            format!(
                "{}/libexec/resources/resources-adjust",
                FLATPAK_APP_PATH.as_str()
            )
        } else {
            format!("{LIBEXECDIR}/resources-adjust")
        };

        let adjust_string = affinity
            .into_iter()
            .map(|b| if b { '1' } else { '0' })
            .collect::<String>();

        let result = Self::maybe_pkexec_command(
            adjust_path,
            [
                self.data.pid.to_string(),
                niceness.to_string(),
                adjust_string,
            ],
        );

        if let Ok(return_code) = result {
            if return_code == 0 {
                info!("Successfully adjusted {}", self.data.pid);
                Ok(())
            } else {
                bail!("non-zero return code: {return_code}")
            }
        } else if let Err(err) = result {
            Err(err)
        } else {
            bail!("unknown error")
        }
    }

    pub fn execute_process_action(&self, action: ProcessAction) -> Result<()> {
        let action_string = action.to_string();

        let kill_path = if *IS_FLATPAK {
            format!(
                "{}/libexec/resources/resources-kill",
                FLATPAK_APP_PATH.as_str()
            )
        } else {
            format!("{LIBEXECDIR}/resources-kill")
        };

        let result = Self::maybe_pkexec_command(
            kill_path,
            [self.data.pid.to_string(), action_string.clone()],
        );

        if let Ok(return_code) = result {
            if return_code == 0 || return_code == 3 {
                info!("Successfully {action_string}ed {}", self.data.pid);
                Ok(())
            } else {
                error!(
                    "Couldn't {action_string} {}, return_code: {return_code}",
                    self.data.pid
                );
                bail!("non-zero return code: {return_code}")
            }
        } else if let Err(err) = result {
            error!(
                "Unknown error while trying to {action_string} {}\n{err}\n{}",
                self.data.pid,
                err.backtrace()
            );
            Err(err)
        } else {
            bail!("unknown error")
        }
    }

    #[must_use]
    pub fn cpu_time_ratio(&self) -> f32 {
        if self.cpu_time_last == 0 {
            0.0
        } else {
            let delta_cpu_time = (self
                .data
                .user_cpu_time
                .saturating_add(self.data.system_cpu_time))
            .saturating_sub(self.cpu_time_last) as f32
                * 1000.0;
            let delta_time = self.data.timestamp.saturating_sub(self.timestamp_last);

            (delta_cpu_time / (delta_time * *TICK_RATE as u64 * *NUM_CPUS as u64) as f32)
                .finite_or_default()
        }
    }

    #[must_use]
    pub fn read_speed(&self) -> Option<f64> {
        let (Some(read_bytes), Some(read_bytes_last)) =
            (self.data.read_bytes, self.read_bytes_last)
        else {
            return None;
        };

        if self.timestamp_last == 0 {
            return Some(0.0);
        }

        // the system clock may have been turned back since the last sample, in which case the
        // length of the interval is unknown
        let time_delta = self.millis_since_last_sample()?;

        Some(((read_bytes.saturating_sub(read_bytes_last)) as f64 / time_delta) * 1000.0)
    }

    #[must_use]
    pub fn write_speed(&self) -> Option<f64> {
        let (Some(write_bytes), Some(write_bytes_last)) =
            (self.data.write_bytes, self.write_bytes_last)
        else {
            return None;
        };

        if self.timestamp_last == 0 {
            return Some(0.0);
        }

        let time_delta = self.millis_since_last_sample()?;

        Some(((write_bytes.saturating_sub(write_bytes_last)) as f64 / time_delta) * 1000.0)
    }

    /// The milliseconds between the last two samples of this process, or `None` if there weren't
    /// any because the system clock was turned back in the meantime.
    #[must_use]
    fn millis_since_last_sample(&self) -> Option<f64> {
        let millis = self.data.timestamp.saturating_sub(self.timestamp_last) as f64;

        (millis > 0.0).then_some(millis)
    }

    /// The highest load this process puts on its GPUs, as a fraction between 0 and 1.
    ///
    /// NaN if none of the GPUs the process uses reports its graphics engine, which is the case
    /// for GPUs on a legacy NVIDIA driver branch, for example. A process that doesn't use any GPU
    /// has a usage of 0.
    #[must_use]
    pub fn gpu_usage(&self) -> f32 {
        self.engine_usage(GpuEngine::Graphics)
    }

    /// Like [`Self::gpu_usage`], but for the video encoders of the process' GPUs.
    #[must_use]
    pub fn enc_usage(&self) -> f32 {
        self.engine_usage(GpuEngine::Encoder)
    }

    /// Like [`Self::gpu_usage`], but for the video decoders of the process' GPUs.
    #[must_use]
    pub fn dec_usage(&self) -> f32 {
        self.engine_usage(GpuEngine::Decoder)
    }

    /// The highest load this process puts on `engine` among all of its GPUs that report the
    /// engine. NaN if none of them does.
    #[must_use]
    fn engine_usage(&self, engine: GpuEngine) -> f32 {
        let mut returned_gpu_usage = f32::NAN;

        for (gpu, usage) in &self.data.gpu_usage_stats {
            let old_usage = self.gpu_usage_stats_last.get(gpu);

            if let Some(this_gpu_usage) =
                engine.fraction(usage, old_usage, self.data.timestamp, self.timestamp_last)
            {
                if returned_gpu_usage.is_nan() || this_gpu_usage > returned_gpu_usage {
                    returned_gpu_usage = this_gpu_usage;
                }
            }
        }

        returned_gpu_usage
    }

    /// How many bytes of memory this process occupies on its GPUs, or `None` if none of them
    /// reports its memory usage per process.
    #[must_use]
    pub fn gpu_mem_usage(&self) -> Option<u64> {
        self.data
            .gpu_usage_stats
            .values()
            .filter(|stats| stats.mem_reported)
            .map(|stats| stats.mem)
            .reduce(u64::saturating_add)
    }

    #[must_use]
    pub fn starttime(&self) -> f64 {
        self.data.starttime as f64 / *TICK_RATE as f64
    }

    pub fn running_since(&self) -> Result<GString> {
        boot_time()
            .and_then(|boot_time| {
                boot_time
                    .add_seconds(self.starttime())
                    .context("unable to add seconds to boot time")
            })
            .and_then(|time| time.format("%c").context("unable to format running_since"))
    }

    pub fn sanitize_cmdline<S: AsRef<str>>(cmdline: S) -> Option<String> {
        let cmdline = cmdline.as_ref();
        if cmdline.is_empty() {
            None
        } else {
            Some(cmdline.replace('\0', " "))
        }
    }
}

#[cfg(test)]
mod test {
    use process_data::ProcessData;

    use super::*;

    fn stats(value: u64, reported: bool, nvidia: bool) -> GpuUsageStats {
        GpuUsageStats {
            gfx: value,
            mem: value,
            enc: value,
            dec: value,
            gfx_reported: reported,
            enc_reported: reported,
            dec_reported: reported,
            mem_reported: reported,
            nvidia,
        }
    }

    #[test]
    fn gpu_memory_is_only_summed_up_for_gpus_that_report_it() {
        let mut data = ProcessData::default();

        // no GPU at all: a process that doesn't use any
        assert_eq!(Process::from_process_data(data.clone()).gpu_mem_usage(), None);

        // a GPU that doesn't report its memory per process
        data.gpu_usage_stats.insert(PciSlot::default(), stats(50, false, true));
        assert_eq!(Process::from_process_data(data.clone()).gpu_mem_usage(), None);

        // ...and one that does
        data.gpu_usage_stats.insert(PciSlot::new(0, 1, 0, 0), stats(100, true, false));
        assert_eq!(Process::from_process_data(data.clone()).gpu_mem_usage(), Some(100));

        // a second one that does, because of a second GPU or only a second file descriptor
        data.gpu_usage_stats.insert(PciSlot::new(0, 2, 0, 0), stats(20, true, false));
        assert_eq!(Process::from_process_data(data).gpu_mem_usage(), Some(120));
    }

    #[test]
    fn engines_the_gpu_doesnt_report_have_no_fraction() {
        let new = stats(50, false, false);
        let old = stats(0, false, false);

        assert_eq!(
            GpuEngine::Graphics.fraction(&new, Some(&old), 2_000, 1_000),
            None
        );
    }

    #[test]
    fn engines_without_a_previous_sample_have_no_fraction() {
        let new = stats(50, true, false);

        assert_eq!(GpuEngine::Graphics.fraction(&new, None, 2_000, 1_000), None);
    }

    #[test]
    fn nvidia_percentages_are_taken_as_they_are() {
        let new = stats(37, true, true);
        let old = stats(0, true, true);

        assert_eq!(GpuEngine::Encoder.fraction(&new, Some(&old), 0, 0), Some(0.37));
    }

    #[test]
    fn busy_nanoseconds_become_a_fraction_of_the_elapsed_time() {
        // the engine was busy for 500 ms of the 1000 ms between the two samples
        let new = stats(1_500_000_000, true, false);
        let old = stats(1_000_000_000, true, false);
        assert_eq!(
            GpuEngine::Decoder.fraction(&new, Some(&old), 3_000, 2_000),
            Some(0.5)
        );

        // an engine that hadn't been used at the previous sample reads 0 for the interval
        let old = stats(0, true, false);
        assert_eq!(
            GpuEngine::Decoder.fraction(&new, Some(&old), 3_000, 2_000),
            Some(0.0)
        );
    }

    #[test]
    fn summing_fractions_leaves_out_unreported_engines() {
        assert_eq!(sum_fractions([0.25, f32::NAN, 0.5].into_iter()), 0.75);
        assert!(sum_fractions([f32::NAN, f32::NAN].into_iter()).is_nan());
        assert_eq!(sum_fractions(std::iter::empty()), 0.0);
    }

    /// A process whose previous sample was `read_bytes_last` bytes at `timestamp_last` and whose
    /// current sample is `read_bytes` bytes at `timestamp`.
    fn process_with_samples(
        timestamp_last: u64,
        read_bytes_last: Option<u64>,
        timestamp: u64,
        read_bytes: Option<u64>,
    ) -> Process {
        let data = ProcessData {
            timestamp,
            read_bytes,
            ..Default::default()
        };

        let mut process = Process::from_process_data(data);
        process.timestamp_last = timestamp_last;
        process.read_bytes_last = read_bytes_last;
        process
    }

    #[test]
    fn speeds_are_bytes_per_second() {
        // 2000 bytes in 1000 ms
        let process = process_with_samples(5_000, Some(1_000), 6_000, Some(3_000));
        assert_eq!(process.read_speed(), Some(2_000.0));

        // the very first sample of a process
        let process = process_with_samples(0, Some(0), 6_000, Some(3_000));
        assert_eq!(process.read_speed(), Some(0.0));

        // I/O statistics aren't available for every process
        let process = process_with_samples(5_000, None, 6_000, None);
        assert_eq!(process.read_speed(), None);
    }

    #[test]
    fn speeds_are_undeterminable_if_the_clock_was_turned_back() {
        // the system clock was set back by a second between the two samples
        let process = process_with_samples(5_000, Some(1_000), 4_000, Some(2_000));
        assert_eq!(process.read_speed(), None);

        // the clock was set to the very same time again
        let process = process_with_samples(5_000, Some(1_000), 5_000, Some(2_000));
        assert_eq!(process.read_speed(), None);
    }
}
