use anyhow::{Context, Result, bail};
use log::{debug, info, warn};
use nvml_wrapper::{
    enum_wrappers::device::{Clock, TemperatureSensor},
    error::NvmlError,
    Nvml,
};
use process_data::{init_nvml, pci_slot::PciSlot};
use strum_macros::Display;

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{LazyLock, Mutex, PoisonError, OnceLock},
};

static NVML: LazyLock<Result<Nvml, NvmlError>> = LazyLock::new(|| {
    let nvml = init_nvml();

    if let Err(error) = nvml.as_ref() {
        warn!("Connection to NVML failed, reason: {error}");
    } else {
        debug!("Successfully connected to NVML");
    }

    nvml
});

use crate::utils::pci::Device;

use super::{GpuImpl, nvctrl};

/// The interfaces a GPU sensor can be read through.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Display)]
enum SensorSource {
    #[strum(serialize = "NVML")]
    Nvml,
    #[strum(serialize = "NV-CONTROL")]
    Nvctrl,
    #[strum(serialize = "sysfs")]
    Sysfs,
    #[strum(serialize = "nothing")]
    Unavailable,
}

/// Which interface every sensor of every GPU was last read through. Only used for logging, so
/// that it stays visible where the displayed numbers come from.
static SENSOR_SOURCES: LazyLock<Mutex<HashMap<(PciSlot, &'static str), SensorSource>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Debug, Default, Clone)]

pub struct NvidiaGpu {
    pub device: Option<&'static Device>,
    pub pci_slot: PciSlot,
    pub driver: String,
    pci_slot_string: String,
    sysfs_path: PathBuf,
    first_hwmon_path: Option<PathBuf>,

    /// This GPU's NV-CONTROL target, looked up the first time it is needed. `None` if NV-CONTROL
    /// is unavailable or doesn't know this GPU.
    nvctrl_target: OnceLock<Option<u16>>,

    /// See [`NvidiaGpu::shares_media_engine`].
    shared_media_engine: OnceLock<bool>,
}

impl NvidiaGpu {
    pub fn new(
        device: Option<&'static Device>,
        pci_slot: PciSlot,
        driver: String,
        sysfs_path: PathBuf,
        first_hwmon_path: Option<PathBuf>,
    ) -> Self {
        Self {
            device,
            pci_slot,
            driver,
            pci_slot_string: pci_slot.to_string(),
            sysfs_path,
            first_hwmon_path,
            nvctrl_target: OnceLock::new(),
            shared_media_engine: OnceLock::new(),
        }
    }

    fn nvml_device<S: AsRef<str>>(pci_slot: S) -> Result<nvml_wrapper::Device<'static>> {
        NVML.as_ref()
            .context("unable to establish NVML connection")
            .and_then(|nvml| {
                nvml.device_by_pci_bus_id(pci_slot.as_ref())
                    .context("failed to get GPU through NVML with PCI slot")
            })
    }

    /// Whether NVML is able to answer `query` for this GPU. GPUs that are stuck on a legacy
    /// driver branch answer many queries with `NVML_ERROR_NOT_SUPPORTED`.
    fn nvml_answers(&self, query: impl FnOnce(nvml_wrapper::Device<'static>) -> Result<()>) -> bool {
        Self::nvml_device(&self.pci_slot_string)
            .and_then(|device| query(device))
            .is_ok()
    }

    /// Runs `query` against this GPU's NV-CONTROL target and returns its value. Returns `None` if
    /// NV-CONTROL is unavailable (anything but an X11 session with NVIDIA's X driver), if it
    /// doesn't know this GPU or if it has no value for the query.
    fn nvctrl_query<T>(
        &self,
        query: impl FnOnce(&nvctrl::NvControl, u16) -> nvctrl::Result<Option<T>>,
    ) -> Option<T> {
        let Some(target) = *self.nvctrl_target.get_or_init(|| {
            let target = nvctrl::target_for_pci(self.pci_slot);

            debug!(
                "NV-CONTROL target of GPU {}: {}",
                self.pci_slot,
                target.map_or_else(|| "none".into(), |target| target.to_string())
            );

            target
        }) else {
            return None;
        };

        nvctrl::with_control(|control| {
            let control = control?;

            match query(control, target) {
                Ok(value) => value,
                Err(error) => {
                    // most likely the driver doesn't support this attribute on this GPU
                    debug!("NV-CONTROL query for GPU {} failed: {error}", self.pci_slot);
                    None
                }
            }
        })
    }

    /// Whether this GPU has one shared video engine for encoding and decoding instead of two
    /// separate ones, in which case there is no way to tell the two apart.
    ///
    /// NVML is asked first: if it can report encoder and decoder separately, they are separate.
    /// If it can't (NVML only learned that with newer GPU generations), the only remaining source
    /// is NV-CONTROL's `video` engine, which doesn't distinguish between them either.
    fn shares_media_engine(&self) -> bool {
        *self.shared_media_engine.get_or_init(|| {
            let separate_engines = self.nvml_answers(|device| {
                Ok(device
                    .encoder_utilization()
                    .and_then(|_| device.decoder_utilization())
                    .map(|_| ())?)
            });

            // queried directly instead of through `media_engine_usage`, which calls this function
            let shared_engine = !separate_engines
                && self
                    .nvctrl_query(|control, target| control.utilization(target))
                    .is_some_and(|utilization| utilization.video.is_some());

            if separate_engines {
                debug!(
                    "GPU {}: NVML reports encoder and decoder usage separately",
                    self.pci_slot
                );
            } else if shared_engine {
                info!(
                    "GPU {}: NVML can't tell this GPU's video engine apart, its shared load is shown as combined video encoder/decoder usage",
                    self.pci_slot
                );
            } else {
                info!(
                    "GPU {}: no interface reports this GPU's video engine usage, it will be shown as N/A",
                    self.pci_slot
                );
            }

            shared_engine
        })
    }

    /// The load of this GPU's shared video engine in percent, see [`Self::shares_media_engine`].
    fn media_engine_usage(&self) -> Option<isize> {
        if !self.shares_media_engine() {
            return None;
        }

        let usage = self.nvctrl_query(|control, target| control.utilization(target))
            .and_then(|utilization| utilization.video)
            .map(|video| video as isize);

        if usage.is_some() {
            self.note_source("video encoder/decoder usage", SensorSource::Nvctrl);
        }

        usage
    }

    fn note_source(&self, sensor: &'static str, source: SensorSource) {
        let mut sources = SENSOR_SOURCES
            .lock()
            .unwrap_or_else(PoisonError::into_inner);

        if sources.insert((self.pci_slot, sensor), source) != Some(source) {
            if source == SensorSource::Unavailable {
                info!(
                    "GPU {}: {sensor} is reported by neither NVML, NV-CONTROL nor sysfs, it will be shown as N/A",
                    self.pci_slot
                );
            } else {
                info!(
                    "GPU {}: {sensor} is read from {source}",
                    self.pci_slot
                );
            }
        }
    }

    /// Reads one sensor of this GPU.
    ///
    /// NVIDIA GPUs of different generations and driver branches expose different subsets of their
    /// sensors through each interface, so every source is tried on its own and only used if it
    /// actually returns a value: NVML first, then NV-CONTROL, then sysfs and hwmon. If none of
    /// them knows the sensor, `Err` is returned and the UI shows "N/A".
    fn read_sensor<T>(
        &self,
        sensor: &'static str,
        nvml: impl FnOnce(nvml_wrapper::Device<'static>) -> Result<T>,
        nvctrl: impl FnOnce() -> Option<T>,
        sysfs: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        if let Ok(value) = Self::nvml_device(&self.pci_slot_string).and_then(|device| nvml(device))
        {
            self.note_source(sensor, SensorSource::Nvml);
            return Ok(value);
        }

        if let Some(value) = nvctrl() {
            self.note_source(sensor, SensorSource::Nvctrl);
            return Ok(value);
        }

        if let Ok(value) = sysfs() {
            self.note_source(sensor, SensorSource::Sysfs);
            return Ok(value);
        }

        self.note_source(sensor, SensorSource::Unavailable);

        bail!("{sensor} is reported by neither NVML, NV-CONTROL nor sysfs for this GPU")
    }

    /// This GPU's graphics engine load in percent as reported by NV-CONTROL.
    fn nvctrl_usage(&self) -> Option<isize> {
        self.nvctrl_query(|control, target| control.utilization(target))
            .and_then(|utilization| utilization.graphics)
            .map(|graphics| graphics as isize)
    }

    /// How much of this GPU's video memory is used in bytes as reported by NV-CONTROL.
    fn nvctrl_used_vram(&self) -> Option<isize> {
        self.nvctrl_query(|control, target| control.memory(target))
            .map(|memory| memory.used_mib as u64 * 1024 * 1024)
            .and_then(|used| isize::try_from(used).ok())
    }

    /// How much video memory this GPU has in bytes as reported by NV-CONTROL.
    fn nvctrl_total_vram(&self) -> Option<isize> {
        self.nvctrl_query(|control, target| control.memory(target))
            .map(|memory| memory.total_mib as u64 * 1024 * 1024)
            .and_then(|total| isize::try_from(total).ok())
    }

    /// This GPU's core temperature in degrees Celsius as reported by NV-CONTROL.
    fn nvctrl_temperature(&self) -> Option<f64> {
        self.nvctrl_query(|control, target| control.temperature(target))
            .map(f64::from)
    }

    /// This GPU's current clock speeds in Hz as reported by NV-CONTROL.
    fn nvctrl_clock_frequencies(&self) -> Option<(f64, f64)> {
        self.nvctrl_query(|control, target| control.clock_frequencies(target))
            .map(|frequencies| (f64::from(frequencies.core_mhz) * 1_000_000.0, f64::from(frequencies.memory_mhz) * 1_000_000.0))
    }
}

impl GpuImpl for NvidiaGpu {
    fn device(&self) -> Option<&'static Device> {
        self.device
    }

    fn pci_slot(&self) -> PciSlot {
        self.pci_slot
    }

    fn driver(&self) -> String {
        self.driver.clone()
    }

    fn sysfs_path(&self) -> PathBuf {
        self.sysfs_path.clone()
    }

    fn first_hwmon(&self) -> Option<PathBuf> {
        self.first_hwmon_path.clone()
    }

    fn name(&self) -> Result<String> {
        Self::nvml_device(&self.pci_slot_string)
            .and_then(|dev| dev.name().context("unable to get name through NVML"))
            .or_else(|_| self.drm_name())
    }

    fn usage(&self) -> Result<isize> {
        self.read_sensor(
            "usage",
            |device| Ok(device.utilization_rates()?.gpu as isize),
            || self.nvctrl_usage(),
            || self.drm_usage(),
        )
    }

    fn encode_usage(&self) -> Result<isize> {
        // GPUs with a shared video engine have no separate encoder load, so the load of the
        // shared engine is reported here; the UI shows it as one combined graph
        if let Some(usage) = self.media_engine_usage() {
            return Ok(usage);
        }

        Self::nvml_device(&self.pci_slot_string)
            .and_then(|dev| {
                dev.encoder_utilization()
                    .context("unable to get encoder utilization through NVML")
            })
            .map(|usage| usage.utilization as isize)
            .context("encode usage is reported by neither NVML nor NV-CONTROL for this GPU")
    }

    fn decode_usage(&self) -> Result<isize> {
        if self.shares_media_engine() {
            // the shared engine is reported as encoder usage, see `encode_usage`
            bail!("this GPU's video engine is shared with its encoder")
        }

        Self::nvml_device(&self.pci_slot_string)
            .and_then(|dev| {
                dev.decoder_utilization()
                    .context("unable to get decoder utilization through NVML")
            })
            .map(|usage| usage.utilization as isize)
            .context("decode usage is reported by neither NVML nor NV-CONTROL for this GPU")
    }

    fn combined_media_engine(&self) -> bool {
        self.shares_media_engine()
    }

    fn used_vram(&self) -> Result<isize> {
        self.read_sensor(
            "used VRAM",
            |device| Ok(device.memory_info()?.used as isize),
            || self.nvctrl_used_vram(),
            || self.drm_used_vram(),
        )
    }

    fn total_vram(&self) -> Result<isize> {
        self.read_sensor(
            "total VRAM",
            |device| Ok(device.memory_info()?.total as isize),
            || self.nvctrl_total_vram(),
            || self.drm_total_vram(),
        )
    }

    fn temperature(&self) -> Result<f64> {
        self.read_sensor(
            "temperature",
            |device| Ok(device.temperature(TemperatureSensor::Gpu)? as f64),
            || self.nvctrl_temperature(),
            || self.hwmon_temperature(),
        )
    }

    fn power_usage(&self) -> Result<f64> {
        // neither NV-CONTROL nor sysfs has a value NVML wouldn't have
        self.read_sensor(
            "power usage",
            |device| Ok(device.power_usage()? as f64 / 1000.0),
            || None,
            || self.hwmon_power_usage(),
        )
    }

    fn core_frequency(&self) -> Result<f64> {
        self.read_sensor(
            "GPU frequency",
            |device| Ok(device.clock_info(Clock::Graphics)? as f64 * 1_000_000.0),
            || self.nvctrl_clock_frequencies().map(|frequencies| frequencies.0),
            || self.hwmon_core_frequency(),
        )
    }

    fn vram_frequency(&self) -> Result<f64> {
        self.read_sensor(
            "video memory frequency",
            |device| Ok(device.clock_info(Clock::Memory)? as f64 * 1_000_000.0),
            || self.nvctrl_clock_frequencies().map(|frequencies| frequencies.1),
            || self.hwmon_vram_frequency(),
        )
    }

    fn power_cap(&self) -> Result<f64> {
        self.read_sensor(
            "power cap",
            |device| Ok(device.power_management_limit()? as f64 / 1000.0),
            || None,
            || self.hwmon_power_cap(),
        )
    }

    fn power_cap_max(&self) -> Result<f64> {
        self.read_sensor(
            "max power cap",
            |device| {
                Ok(device.power_management_limit_constraints()?.max_limit as f64 / 1000.0)
            },
            || None,
            || self.hwmon_power_cap_max(),
        )
    }
}
