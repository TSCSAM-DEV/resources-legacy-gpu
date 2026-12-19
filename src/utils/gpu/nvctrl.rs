//! A small client for NVIDIA's NV-CONTROL X extension.
//!
//! NVML is the primary source for NVIDIA sensors, but not every GPU reports every sensor
//! through it: GPUs that are stuck on a legacy driver branch answer
//! `NVML_ERROR_NOT_SUPPORTED` for utilization, clock speeds and the video engines, while the
//! very same numbers are available through NV-CONTROL, the X extension `nvidia-settings` talks
//! to.
//!
//! This module issues the few NV-CONTROL requests Resources needs directly over a plain X11
//! connection, so neither `libXNVCtrl` nor `libX11` has to be installed. It is only ever used
//! as a fallback: where there is no NVIDIA X driver on the other end (Wayland sessions, systems
//! without NVIDIA GPUs) connecting simply yields nothing and callers see `None`.
//!
//! The wire format and the protocol constants below are defined by `nv_control.h` and
//! `NVCtrl.h` from NVIDIA's `nvidia-settings` source distribution, which NVIDIA publishes under
//! the MIT license (see `debian/copyright`).

use std::{
    fmt,
    io::IoSlice,
    sync::{LazyLock, Mutex, PoisonError},
};

use log::debug;
use process_data::pci_slot::PciSlot;
use x11rb::{
    connection::{Connection as _, RequestConnection},
    errors::{ConnectionError, ParseError, ReplyError},
    rust_connection::RustConnection,
    x11_utils::TryParse,
};

/// The name the NVIDIA X driver registers its extension under.
const EXTENSION_NAME: &str = "NV-CONTROL";

// Request opcodes, see `nv_control.h`.
const QUERY_ATTRIBUTE: u8 = 2;
const QUERY_STRING_ATTRIBUTE: u8 = 4;
const QUERY_TARGET_COUNT: u8 = 24;

// Target type, see `NVCtrl.h`.
const TARGET_TYPE_GPU: u16 = 1;

// Attributes, see `NVCtrl.h`.
const GPU_CURRENT_CLOCK_FREQS: u32 = 93;
const GPU_CORE_TEMPERATURE: u32 = 60;
const PCI_BUS: u32 = 239;
const PCI_DEVICE: u32 = 240;
const PCI_FUNCTION: u32 = 241;
const TOTAL_DEDICATED_GPU_MEMORY: u32 = 393;
const USED_DEDICATED_GPU_MEMORY: u32 = 394;
const STRING_GPU_UTILIZATION: u32 = 53;

/// The first byte of every X11 reply.
const X_REPLY: u8 = 1;

/// The size every X11 reply starts with; longer replies carry their data after it.
const X_REPLY_HEADER_LEN: usize = 32;

/// Why NV-CONTROL can't be used on a system. Every variant is a perfectly normal situation, so
/// this is only meant for logging.
#[derive(Debug)]
pub enum Unavailable {
    /// `$DISPLAY` is unset or no X server could be reached.
    NoXServer(String),
    /// The X server is reachable but doesn't offer NV-CONTROL, i.e. it isn't running NVIDIA's
    /// driver. This is the case for Xwayland sessions, for example.
    MissingExtension,
}

impl fmt::Display for Unavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoXServer(reason) => write!(f, "no X server to connect to ({reason})"),
            Self::MissingExtension => write!(f, "the X server doesn't provide NV-CONTROL"),
        }
    }
}

#[derive(Debug)]
pub enum Error {
    /// The X server rejected a request, typically because the driver doesn't support the
    /// requested attribute on this GPU.
    X11(ReplyError),
    /// The server's reply didn't have the layout the NV-CONTROL protocol defines.
    MalformedReply,
}

impl From<ReplyError> for Error {
    fn from(error: ReplyError) -> Self {
        Self::X11(error)
    }
}

impl From<ConnectionError> for Error {
    fn from(error: ConnectionError) -> Self {
        Self::X11(ReplyError::ConnectionError(error))
    }
}

/// X11 errors are never equal to anything; this only exists so that tests can compare replies.
#[cfg(test)]
impl PartialEq for Error {
    fn eq(&self, other: &Self) -> bool {
        matches!(self, Self::MalformedReply) && matches!(other, Self::MalformedReply)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::X11(error) => write!(f, "NV-CONTROL request failed: {error}"),
            Self::MalformedReply => write!(f, "malformed NV-CONTROL reply"),
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// Where a GPU sits on the PCI bus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PciLocation {
    pub bus: u8,
    pub device: u8,
    pub function: u8,
}

impl PciLocation {
    /// Whether this is the device at `pci_slot`. NV-CONTROL doesn't report the PCI domain, so
    /// callers have to make sure that `pci_slot` is in domain 0 themselves.
    fn matches(self, pci_slot: PciSlot) -> bool {
        self.bus == pci_slot.bus && self.device == pci_slot.number && self.function == pci_slot.function
    }
}

/// The load of a GPU's engines in percent. Not every GPU reports every engine.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Utilization {
    pub graphics: Option<u8>,
    pub memory: Option<u8>,
    /// The GPU's video engine. On GPUs without separate encoder and decoder counters (Fermi,
    /// for example), this is the one shared media engine.
    pub video: Option<u8>,
}

/// A GPU's current clock speeds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClockFrequencies {
    pub core_mhz: u16,
    pub memory_mhz: u16,
}

/// A GPU's dedicated video memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Memory {
    pub used_mib: u32,
    pub total_mib: u32,
}

/// An untyped X11 reply: the raw bytes as the server sent them.
struct RawReply(Vec<u8>);

impl TryParse for RawReply {
    fn try_parse(value: &[u8]) -> std::result::Result<(Self, &[u8]), ParseError> {
        Ok((Self(value.to_vec()), &[]))
    }
}

/// A connection to an X server that provides the NV-CONTROL extension.
///
/// Every query is one synchronous round trip to the server. Values are deliberately not cached.
pub struct NvControl {
    connection: RustConnection,
    major_opcode: u8,
}

/// The process-wide connection, established the first time an NVIDIA GPU needs it. It is `None`
/// for the rest of the session if that didn't work.
static NV_CONTROL: LazyLock<Option<Mutex<NvControl>>> = LazyLock::new(|| {
    let control = match NvControl::connect() {
        Ok(control) => {
            debug!("NV-CONTROL is available through the X server");
            Some(Mutex::new(control))
        }
        Err(reason) => {
            debug!("NV-CONTROL is unavailable: {reason}");
            None
        }
    };

    control
});

/// Runs `function` with the shared NV-CONTROL connection, or with `None` if NV-CONTROL is not
/// available on this system.
pub fn with_control<T>(function: impl FnOnce(Option<&NvControl>) -> T) -> T {
    let control = NV_CONTROL
        .as_ref()
        .map(|control| control.lock().unwrap_or_else(PoisonError::into_inner));

    function(control.as_deref())
}

/// Finds the NV-CONTROL GPU target that sits at `pci_slot`.
///
/// NV-CONTROL identifies GPUs by a plain index, so the PCI location of every target has to be
/// asked for and compared. GPUs outside PCI domain 0 can't be matched unambiguously because
/// NV-CONTROL doesn't report the domain, so they are never matched.
pub fn target_for_pci(pci_slot: PciSlot) -> Option<u16> {
    if pci_slot.domain != 0 {
        return None;
    }

    with_control(|control| {
        let control = control?;
        let count = control.gpu_count().ok()?;

        // whether any target told us where it sits; drivers that can't do that are very old
        let mut any_location_known = false;

        for target in 0..count {
            match control.pci_location(target) {
                Ok(Some(location)) => {
                    any_location_known = true;
                    if location.matches(pci_slot) {
                        return Some(target);
                    }
                }
                _ => {}
            }
        }

        // Without PCI locations the only safe conclusion is that a lone target has to be this GPU.
        (!any_location_known && count == 1).then_some(0)
    })
}

impl NvControl {
    /// Connects to the X server named by `$DISPLAY`, like any other X11 client.
    pub fn connect() -> std::result::Result<Self, Unavailable> {
        let (connection, _screen) =
            x11rb::connect(None).map_err(|error| Unavailable::NoXServer(error.to_string()))?;

        let extension = connection
            .extension_information(EXTENSION_NAME)
            .map_err(|error| Unavailable::NoXServer(error.to_string()))?
            .ok_or(Unavailable::MissingExtension)?;

        Ok(Self {
            connection,
            major_opcode: extension.major_opcode,
        })
    }

    /// How many GPUs the NVIDIA driver knows about.
    pub fn gpu_count(&self) -> Result<u16> {
        let reply = self.round_trip(&target_count_request(self.major_opcode))?;
        parse_target_count_reply(&reply)
    }

    /// Where a GPU sits on the PCI bus, if its driver reports that.
    pub fn pci_location(&self, target: u16) -> Result<Option<PciLocation>> {
        let bus = self.query_int(target, PCI_BUS)?;
        let device = self.query_int(target, PCI_DEVICE)?;
        let function = self.query_int(target, PCI_FUNCTION)?;

        let in_range = |value: i32| u8::try_from(value).ok();

        let bus = bus.and_then(in_range);
        let device = device.and_then(in_range);
        let function = function.and_then(in_range);

        Ok(match (bus, device, function) {
            (Some(bus), Some(device), Some(function)) => {
                Some(PciLocation {
                    bus,
                    device,
                    function,
                })
            }
            // at least one of the attributes has no value for this target
            _ => None,
        })
    }

    /// The current load of the GPU's engines in percent.
    pub fn utilization(&self, target: u16) -> Result<Option<Utilization>> {
        let Some(utilization) = self.query_string(target, STRING_GPU_UTILIZATION)? else {
            return Ok(None);
        };

        Ok(Some(parse_utilization(&utilization)))
    }

    /// The GPU's current clock speeds.
    pub fn clock_frequencies(&self, target: u16) -> Result<Option<ClockFrequencies>> {
        let Some(packed) = self.query_int(target, GPU_CURRENT_CLOCK_FREQS)? else {
            return Ok(None);
        };

        // the GPU clock is stored in the upper 16 bits, the memory clock in the lower ones
        Ok(Some(ClockFrequencies {
            core_mhz: (packed >> 16) as u16,
            memory_mhz: (packed & 0xffff) as u16,
        }))
    }

    /// The GPU's core temperature in degrees Celsius.
    pub fn temperature(&self, target: u16) -> Result<Option<u8>> {
        let temperature = self.query_int(target, GPU_CORE_TEMPERATURE)?;
        Ok(temperature.and_then(|temperature| u8::try_from(temperature).ok()))
    }

    /// How much of the GPU's dedicated video memory is used.
    pub fn memory(&self, target: u16) -> Result<Option<Memory>> {
        let used = self.query_int(target, USED_DEDICATED_GPU_MEMORY)?;
        let total = self.query_int(target, TOTAL_DEDICATED_GPU_MEMORY)?;

        let in_mib = |value: i32| u32::try_from(value).ok();

        Ok(match (used.and_then(in_mib), total.and_then(in_mib)) {
            (Some(used_mib), Some(total_mib)) => Some(Memory {
                used_mib,
                total_mib,
            }),
            _ => None,
        })
    }

    /// Queries an integer attribute of a GPU target. `Ok(None)` means the server knows the
    /// attribute but has no value for this target.
    fn query_int(&self, target: u16, attribute: u32) -> Result<Option<i32>> {
        let request = attribute_request(self.major_opcode, QUERY_ATTRIBUTE, target, attribute);
        let reply = self.round_trip(&request)?;

        parse_attribute_reply(&reply)
    }

    /// Queries a string attribute of a GPU target. `Ok(None)` means the server knows the
    /// attribute but has no value for this target.
    fn query_string(&self, target: u16, attribute: u32) -> Result<Option<String>> {
        let request = attribute_request(
            self.major_opcode,
            QUERY_STRING_ATTRIBUTE,
            target,
            attribute,
        );
        let reply = self.round_trip(&request)?;

        parse_string_reply(&reply)
    }

    /// Sends a request and waits for its reply.
    fn round_trip(&self, request: &[u8]) -> Result<Vec<u8>> {
        let cookie = self
            .connection
            .send_request_with_reply::<RawReply>(&[IoSlice::new(request)], Vec::new())?;

        let reply = cookie.reply().map(|reply| reply.0);

        // We never ask for input, but the server still broadcasts a few events (keyboard mapping
        // changes, for example) to every client. Drop whatever has arrived so it can't pile up.
        while matches!(self.connection.poll_for_raw_event(), Ok(Some(_))) {}

        Ok(reply?)
    }
}

/// Encodes a request for an attribute of a target, see `xnvCtrlQueryAttributeReq` and
/// `xnvCtrlQueryStringAttributeReq`.
fn attribute_request(major_opcode: u8, opcode: u8, target: u16, attribute: u32) -> [u8; 16] {
    let mut request = [0; 16];

    request[0] = major_opcode;
    request[1] = opcode;
    request[2..4].copy_from_slice(&4_u16.to_ne_bytes()); // length, in units of 4 bytes
    request[4..6].copy_from_slice(&target.to_ne_bytes()); // target_id
    request[6..8].copy_from_slice(&TARGET_TYPE_GPU.to_ne_bytes()); // target_type
    request[8..12].copy_from_slice(&0_u32.to_ne_bytes()); // display_mask, unused for GPU targets
    request[12..16].copy_from_slice(&attribute.to_ne_bytes());

    request
}

/// Encodes a request for the number of targets of a type, see `xnvCtrlQueryTargetCountReq`.
fn target_count_request(major_opcode: u8) -> [u8; 8] {
    let mut request = [0; 8];

    request[0] = major_opcode;
    request[1] = QUERY_TARGET_COUNT;
    request[2..4].copy_from_slice(&2_u16.to_ne_bytes()); // length, in units of 4 bytes
    request[4..8].copy_from_slice(&(TARGET_TYPE_GPU as u32).to_ne_bytes()); // target_type

    request
}

/// Reads a 32-bit field of a reply.
fn read_u32(reply: &[u8], offset: usize) -> Result<u32> {
    let bytes = reply
        .get(offset..offset + 4)
        .ok_or(Error::MalformedReply)?;

    Ok(u32::from_ne_bytes(
        bytes.try_into().map_err(|_| Error::MalformedReply)?,
    ))
}

/// Checks that a reply has at least the length every X11 reply has.
fn check_header(reply: &[u8]) -> Result<()> {
    if reply.first() == Some(&X_REPLY) && reply.len() >= X_REPLY_HEADER_LEN {
        Ok(())
    } else {
        Err(Error::MalformedReply)
    }
}

/// Interprets a reply to an integer attribute query, see `xnvCtrlQueryAttributeReply`.
fn parse_attribute_reply(reply: &[u8]) -> Result<Option<i32>> {
    check_header(reply)?;

    let flags = read_u32(reply, 8)?;
    let value = read_u32(reply, 12)? as i32;

    // a reply without the flags set means "there is no value for this attribute"
    Ok((flags != 0).then_some(value))
}

/// Interprets a reply to a string attribute query, see `xnvCtrlQueryStringAttributeReply`.
fn parse_string_reply(reply: &[u8]) -> Result<Option<String>> {
    check_header(reply)?;

    let flags = read_u32(reply, 8)?;
    let length = read_u32(reply, 12)? as usize;

    if flags == 0 {
        return Ok(None);
    }

    // the string is padded to a multiple of 4 bytes, so cut it at its length and at its
    // terminating NUL, whichever comes first
    let string = reply[X_REPLY_HEADER_LEN..]
        .iter()
        .take(length)
        .copied()
        .take_while(|&byte| byte != 0)
        .collect::<Vec<u8>>();

    Ok(Some(String::from_utf8_lossy(&string).into_owned()))
}

/// Interprets a reply to a target count query, see `xnvCtrlQueryTargetCountReply`.
fn parse_target_count_reply(reply: &[u8]) -> Result<u16> {
    check_header(reply)?;

    let count = read_u32(reply, 8)?;

    Ok(u16::try_from(count).map_err(|_| Error::MalformedReply)?)
}

/// Parses the value of `NV_CTRL_STRING_GPU_UTILIZATION`, a comma-separated list of
/// `token=value` pairs such as `graphics=45, memory=6, video=0, PCIe=0`. Not every GPU reports
/// every token, and drivers may add new ones, so unknown or malformed tokens are ignored.
fn parse_utilization(utilization: &str) -> Utilization {
    let mut parsed = Utilization::default();

    for pair in utilization.split(',') {
        let Some((token, value)) = pair.split_once('=') else {
            continue;
        };
        let value = value.trim().parse::<u8>().ok();

        match token.trim() {
            "graphics" => parsed.graphics = value,
            "memory" => parsed.memory = value,
            "video" => parsed.video = value,
            _ => {}
        }
    }

    parsed
}

#[cfg(test)]
mod test {
    use super::*;

    /// Builds the request byte by byte from the fields of `xnvCtrlQueryAttributeReq`.
    fn expected_attribute_request(
        major_opcode: u8,
        opcode: u8,
        target_id: u16,
        target_type: u16,
        display_mask: u32,
        attribute: u32,
    ) -> [u8; 16] {
        let mut expected = [0; 16];
        expected[0] = major_opcode;
        expected[1] = opcode;
        expected[2..4].copy_from_slice(&4_u16.to_ne_bytes());
        expected[4..6].copy_from_slice(&target_id.to_ne_bytes());
        expected[6..8].copy_from_slice(&target_type.to_ne_bytes());
        expected[8..12].copy_from_slice(&display_mask.to_ne_bytes());
        expected[12..16].copy_from_slice(&attribute.to_ne_bytes());
        expected
    }

    #[test]
    fn attribute_request_layout() {
        assert_eq!(
            attribute_request(156, QUERY_ATTRIBUTE, 0, GPU_CURRENT_CLOCK_FREQS),
            expected_attribute_request(156, 2, 0, 1, 0, 93)
        );
        assert_eq!(
            attribute_request(200, QUERY_STRING_ATTRIBUTE, 2, STRING_GPU_UTILIZATION),
            expected_attribute_request(200, 4, 2, 1, 0, 53)
        );
        assert_eq!(
            attribute_request(255, QUERY_ATTRIBUTE, 258, PCI_FUNCTION),
            expected_attribute_request(255, 2, 258, 1, 0, 241)
        );
    }

    #[test]
    fn target_count_request_layout() {
        // `xnvCtrlQueryTargetCountReq`: major opcode, request type, length, target type
        let mut expected = [0; 8];
        expected[0] = 156;
        expected[1] = 24;
        expected[2..4].copy_from_slice(&2_u16.to_ne_bytes());
        expected[4..8].copy_from_slice(&1_u32.to_ne_bytes());

        assert_eq!(target_count_request(156), expected);
    }

    #[test]
    fn attribute_reply() {
        let mut reply = [0_u8; 32];
        reply[0] = X_REPLY;
        reply[12..16].copy_from_slice(&45810560_u32.to_ne_bytes()); // 699 MHz core, 896 MHz memory

        assert_eq!(parse_attribute_reply(&reply), Ok(None)); // no flags, no value

        reply[8] = 1;
        assert_eq!(parse_attribute_reply(&reply), Ok(Some(45810560)));
    }

    #[test]
    fn negative_attribute_reply() {
        let mut reply = [0_u8; 32];
        reply[0] = X_REPLY;
        reply[8] = 1;
        reply[12..16].copy_from_slice(&(-5_i32).to_ne_bytes());

        assert_eq!(parse_attribute_reply(&reply), Ok(Some(-5)));
    }

    fn is_malformed<T>(result: Result<T>) -> bool {
        matches!(result, Err(Error::MalformedReply))
    }

    #[test]
    fn malformed_replies() {
        assert!(is_malformed(parse_attribute_reply(&[0_u8; 32]))); // not a reply
        assert!(is_malformed(parse_attribute_reply(&[1_u8; 31]))); // too short
        assert!(is_malformed(parse_string_reply(&[])));
        assert!(is_malformed(parse_target_count_reply(&[1_u8; 12])));
    }

    #[test]
    fn string_reply() {
        let utilization = "graphics=45, memory=6, video=0, PCIe=0";
        let mut reply = vec![0_u8; 32];
        reply[0] = X_REPLY;

        // no flags, no string
        assert_eq!(parse_string_reply(&reply), Ok(None));

        reply[8] = 1;
        reply[12..16].copy_from_slice(&(utilization.len() as u32).to_ne_bytes());
        reply.extend_from_slice(utilization.as_bytes());
        reply.extend_from_slice(&[0, 0, 0]); // padding

        assert_eq!(parse_string_reply(&reply), Ok(Some(utilization.to_string())));
    }

    #[test]
    fn string_reply_is_cut_at_nul_and_length() {
        let mut reply = vec![0_u8; 32];
        reply[0] = X_REPLY;
        reply[8] = 1;
        reply[12..16].copy_from_slice(&5_u32.to_ne_bytes()); // length
        reply.extend_from_slice(b"video");

        // a longer length than there are bytes must not panic
        reply[12..16].copy_from_slice(&100_u32.to_ne_bytes());
        assert_eq!(parse_string_reply(&reply), Ok(Some("video".to_string())));

        // a NUL before the announced length ends the string
        reply[12..16].copy_from_slice(&8_u32.to_ne_bytes());
        reply.extend_from_slice(b"\0xyz");
        assert_eq!(parse_string_reply(&reply), Ok(Some("video".to_string())));
    }

    #[test]
    fn target_count_reply() {
        let mut reply = [0_u8; 32];
        reply[0] = X_REPLY;
        reply[8..12].copy_from_slice(&2_u32.to_ne_bytes());
        assert_eq!(parse_target_count_reply(&reply), Ok(2));

        reply[8..12].copy_from_slice(&u32::MAX.to_ne_bytes());
        assert!(matches!(
            parse_target_count_reply(&reply),
            Err(Error::MalformedReply)
        ));
    }

    #[test]
    fn utilization_string() {
        assert_eq!(
            parse_utilization("graphics=45, memory=6, video=0, PCIe=0"),
            Utilization {
                graphics: Some(45),
                memory: Some(6),
                video: Some(0),
            }
        );
    }

    #[test]
    fn utilization_string_without_video_engine() {
        // a GPU that doesn't report a video engine leaves the token out
        assert_eq!(
            parse_utilization("graphics=100, memory=12, PCIe=3"),
            Utilization {
                graphics: Some(100),
                memory: Some(12),
                video: None,
            }
        );
    }

    #[test]
    fn utilization_string_with_unknown_tokens() {
        assert_eq!(
            parse_utilization("future_token=1, video = 27 ,bogus, memory=999999"),
            Utilization {
                graphics: None,
                memory: None, // out of range
                video: Some(27),
            }
        );
        assert_eq!(parse_utilization(""), Utilization::default());
    }

    #[test]
    fn clock_frequencies_are_packed() {
        let packed = (699_u32 << 16) | 896;
        assert_eq!(
            ClockFrequencies {
                core_mhz: (packed >> 16) as u16,
                memory_mhz: (packed & 0xffff) as u16,
            },
            ClockFrequencies {
                core_mhz: 699,
                memory_mhz: 896,
            }
        );
    }

    #[test]
    fn pci_location_matches_bus_device_and_function() {
        let location = PciLocation {
            bus: 0x01,
            device: 0x00,
            function: 0x0,
        };
        let same = PciSlot::new(0x0, 0x01, 0x00, 0x0);
        let other_function = PciSlot::new(0x0, 0x01, 0x00, 0x1);
        let other_bus = PciSlot::new(0x0, 0x05, 0x00, 0x0);
        let other_device = PciSlot::new(0x0, 0x01, 0x03, 0x0);
        let other_domain = PciSlot::new(0x1, 0x01, 0x00, 0x0);

        assert!(location.matches(same));
        assert!(!location.matches(other_function));
        assert!(!location.matches(other_bus));
        assert!(!location.matches(other_device));
        assert!(location.matches(other_domain)); // why targets outside domain 0 are never matched
    }

    /// Talks to the X server this test runs on. Run with `cargo test -- --ignored`.
    #[test]
    #[ignore = "needs an X server that provides NV-CONTROL"]
    fn live_nv_control_queries() {
        let control = NvControl::connect().expect("NV-CONTROL is not available");
        let count = control.gpu_count().expect("GPU count");

        for target in 0..count {
            println!("GPU {target}: {:?}", control.pci_location(target));
            println!("GPU {target}: {:?}", control.utilization(target));
            println!("GPU {target}: {:?}", control.clock_frequencies(target));
            println!("GPU {target}: {:?}", control.temperature(target));
            println!("GPU {target}: {:?}", control.memory(target));
        }
    }
}
