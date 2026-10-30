//! A monitor's make, model and serial number, from its EDID.
//!
//! libdisplay-info reads them where its Rust binding supports the installed
//! library. FreeBSD packages libdisplay-info 0.4, which no binding supports
//! yet, so there the three fields come from the EDID base block directly;
//! the make is then the three-letter PNP id (DEL, SAM) rather than its name.

use drm::control::{Device as ControlDevice, connector};
use smithay::reexports::drm;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct MonitorInfo {
    make: Option<String>,
    model: Option<String>,
    serial: Option<String>,
}

impl MonitorInfo {
    pub fn make(&self) -> Option<String> {
        self.make.clone()
    }

    pub fn model(&self) -> Option<String> {
        self.model.clone()
    }

    pub fn serial(&self) -> Option<String> {
        self.serial.clone()
    }
}

#[cfg(not(target_os = "freebsd"))]
pub fn for_connector(device: &impl ControlDevice, connector: connector::Handle) -> Option<MonitorInfo> {
    let info = smithay_drm_extras::display_info::for_connector(device, connector)?;
    Some(MonitorInfo { make: info.make(), model: info.model(), serial: info.serial() })
}

#[cfg(target_os = "freebsd")]
pub fn for_connector(device: &impl ControlDevice, connector: connector::Handle) -> Option<MonitorInfo> {
    let (info, value) = device
        .get_properties(connector)
        .ok()?
        .into_iter()
        .filter_map(|(handle, value)| Some((device.get_property(handle).ok()?, value)))
        .find(|(info, _)| info.name().to_str() == Ok("EDID"))?;
    let blob = info.value_type().convert_value(value).as_blob()?;
    parse(&device.get_property_blob(blob).ok()?)
}

/// The base block (the first 128 bytes): the PNP id, the product code and
/// serial number, and the name and serial descriptors.
#[cfg_attr(not(target_os = "freebsd"), allow(dead_code))]
fn parse(edid: &[u8]) -> Option<MonitorInfo> {
    const HEADER: [u8; 8] = [0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00];
    if edid.len() < 128 || edid[..8] != HEADER {
        return None;
    }
    // Three letters, five bits each, 1 = 'A'.
    let id = u16::from_be_bytes([edid[8], edid[9]]);
    let make: String = [10, 5, 0]
        .iter()
        .map(|shift| ((id >> shift) & 0x1f) as u8)
        .filter(|letter| (1..=26).contains(letter))
        .map(|letter| (b'A' + letter - 1) as char)
        .collect();
    let product = u16::from_le_bytes([edid[10], edid[11]]);
    let number = u32::from_le_bytes([edid[12], edid[13], edid[14], edid[15]]);

    let mut name = None;
    let mut serial = None;
    for descriptor in edid[54..126].as_chunks::<18>().0 {
        // Display descriptors start with three zero bytes, then the tag.
        if descriptor[..3] != [0, 0, 0] {
            continue;
        }
        // Up to 13 bytes of text, ended by a newline and padded with spaces.
        let text = &descriptor[5..];
        let text = text.split(|b| *b == b'\n').next().unwrap_or(text);
        let text = String::from_utf8_lossy(text).trim().to_owned();
        match descriptor[3] {
            0xfc if !text.is_empty() => name = Some(text),
            0xff if !text.is_empty() => serial = Some(text),
            _ => {}
        }
    }
    Some(MonitorInfo {
        make: (make.len() == 3).then_some(make),
        // As libdisplay-info does without a name descriptor.
        model: name.or_else(|| Some(format!("0x{product:04X}"))),
        serial: serial.or_else(|| (number != 0).then(|| format!("0x{number:08X}"))),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edid(name: Option<&str>, serial: Option<&str>) -> Vec<u8> {
        let mut edid = vec![0u8; 128];
        edid[..8].copy_from_slice(&[0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00]);
        // "DEL": D=4, E=5, L=12.
        edid[8..10].copy_from_slice(&((4u16 << 10) | (5 << 5) | 12).to_be_bytes());
        edid[10..12].copy_from_slice(&0xa0c3u16.to_le_bytes());
        edid[12..16].copy_from_slice(&0x1234_5678u32.to_le_bytes());
        for (slot, tag, text) in [(1, 0xfc, name), (2, 0xff, serial)] {
            let Some(text) = text else { continue };
            let at = 54 + slot * 18;
            edid[at + 3] = tag;
            let mut bytes = [b' '; 13];
            bytes[..text.len()].copy_from_slice(text.as_bytes());
            if text.len() < 13 {
                bytes[text.len()] = b'\n';
            }
            edid[at + 5..at + 18].copy_from_slice(&bytes);
        }
        edid
    }

    #[test]
    fn descriptors() {
        let info = parse(&edid(Some("DELL U2720Q"), Some("ABC123"))).unwrap();
        assert_eq!(info.make().as_deref(), Some("DEL"));
        assert_eq!(info.model().as_deref(), Some("DELL U2720Q"));
        assert_eq!(info.serial().as_deref(), Some("ABC123"));
    }

    #[test]
    fn without_descriptors() {
        let info = parse(&edid(None, None)).unwrap();
        assert_eq!(info.model().as_deref(), Some("0xA0C3"));
        assert_eq!(info.serial().as_deref(), Some("0x12345678"));
    }

    #[test]
    fn not_edid() {
        assert_eq!(parse(&[0u8; 128]), None);
        assert_eq!(parse(&edid(None, None)[..100]), None);
    }
}
