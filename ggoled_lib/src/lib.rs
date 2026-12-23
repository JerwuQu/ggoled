pub mod bitmap;
use anyhow::bail;
pub use bitmap::Bitmap;
use hidapi::{HidApi, HidDevice, MAX_REPORT_DESCRIPTOR_SIZE};
use std::{cmp::min, time::Duration};

// NOTE: these work for Arctis Nova Pro but might not for different products!
const SCREEN_REPORT_SPLIT_SZ: usize = 64;
const SCREEN_REPORT_SIZE: usize = 1024;
const SCREEN_WIDTH: usize = 128;
const SCREEN_HEIGHT: usize = 64;

// Arctis Nova Pro Omni (PID 0x2290). Confirmed against a USB capture of
// SteelSeries GG driving the DAC:
// - draw_bitmap (0x93) goes over 1036-byte HID feature reports with report ID 1
// - the base station's own status strip occupies the top 12 rows; GG leaves it
//   alone and draws the 128x52 area below it (y = 12)
// - pixel encoding is the same column-major 1bpp layout as the Nova Pro
const OMNI_REPORT_SIZE: usize = 1036;
const OMNI_Y_OFFSET: usize = 12;
const OMNI_SCREEN_HEIGHT: usize = SCREEN_HEIGHT - OMNI_Y_OFFSET;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeviceModel {
    /// Arctis Nova Pro (Wired/Wireless/Xbox) and Nova Elite
    NovaPro,
    /// Arctis Nova Pro Omni (PID 0x2290)
    NovaProOmni,
}

struct ReportDrawable<'a> {
    bitmap: &'a Bitmap,
    w: usize,
    h: usize,
    dst_x: usize,
    dst_y: usize,
    src_x: usize,
    src_y: usize,
}

/// Builds the `draw_bitmap` (0x93) HID feature report for one drawable region.
///
/// Both device families share the same pixel layout: `[id, 0x93, x, y, w, h]`
/// followed by column-major 1bpp pixels (height padded to a multiple of 8).
/// The Omni differs in report size (1036), report ID (0x01) and has its
/// drawable area start below the base station's 12-row status strip.
fn encode_report(model: DeviceModel, report_id: u8, d: &ReportDrawable) -> Vec<u8> {
    let (report_size, y_offset) = match model {
        DeviceModel::NovaPro => (SCREEN_REPORT_SIZE, 0),
        DeviceModel::NovaProOmni => (OMNI_REPORT_SIZE, OMNI_Y_OFFSET),
    };
    let mut report = vec![0u8; report_size];
    report[0] = report_id; // hid report id
    report[1] = 0x93; // command id
    report[2] = d.dst_x as u8;
    report[3] = (d.dst_y + y_offset) as u8;
    // Pad height to multiple of 8 to align with device blocks.
    let padded_h = d.h.div_ceil(8) * 8;
    report[4] = d.w as u8;
    report[5] = padded_h as u8;
    for y in 0..d.h {
        for x in 0..d.w {
            // NOTE: report has columns rather than rows
            let ri = x * padded_h + y;
            let pi = (d.src_y + y) * d.bitmap.w + (d.src_x + x);
            report[(ri / 8) + 6] |= (d.bitmap.data[pi] as u8) << (ri % 8);
        }
    }
    report
}

#[derive(Debug)]
pub enum DeviceEvent {
    Volume {
        volume: u8,
    },
    Battery {
        headset: u8,
        charging: u8,
    },
    HeadsetConnection {
        wireless: bool,
        bluetooth: bool,
        bluetooth_on: bool,
    },
}

enum DeviceMerge {
    Merged(HidDevice),
    Separate { oled: HidDevice, info: HidDevice },
}
impl DeviceMerge {
    fn oled(&self) -> &HidDevice {
        match self {
            DeviceMerge::Merged(dev) => dev,
            DeviceMerge::Separate { oled, .. } => oled,
        }
    }
    fn info(&self) -> &HidDevice {
        match self {
            DeviceMerge::Merged(dev) => dev,
            DeviceMerge::Separate { info, .. } => info,
        }
    }
}

pub struct Device {
    dev: DeviceMerge,
    model: DeviceModel,
    pub width: usize,
    pub height: usize,
    oled_report_id: u8,
    info_report_id: u8,
}
impl Device {
    /// Connect to a SteelSeries GG device.
    pub fn connect() -> anyhow::Result<Device> {
        let api = HidApi::new()?;

        // Arctis Nova Pro Omni (PID 0x2290): the OLED collection is the vendor
        // usage page 0xFFC0. The DAC exposes a single HID collection for the
        // OLED and status events, so it is always treated as merged.
        if let Some(info) = api
            .device_list()
            .find(|d| d.vendor_id() == 0x1038 && d.product_id() == 0x2290 && d.usage_page() == 0xffc0)
        {
            let Ok(dev) = info.open_device(&api) else {
                bail!("Failed to connect to USB device");
            };
            return Ok(Device {
                dev: DeviceMerge::Merged(dev),
                model: DeviceModel::NovaProOmni,
                width: SCREEN_WIDTH,
                height: OMNI_SCREEN_HEIGHT,
                oled_report_id: 0x01,
                info_report_id: 0x01,
            });
        }

        // Find all connected devices matching given Vendor/Product IDs and interface
        let device_infos: Vec<_> = api
            .device_list()
            .filter(|d| {
                d.vendor_id() == 0x1038 // SteelSeries
        && [
            0x12cb, // Arctis Nova Pro Wired
            0x12cd, // Arctis Nova Pro Wired (Xbox)
            0x12e0, // Arctis Nova Pro Wireless
            0x12e5, // Arctis Nova Pro Wireless (Xbox)
            0x225d, // Arctis Nova Pro Wireless (Xbox White)
            0x2244, // Arctis Nova Elite (base station, unofficial/untested - see issue #26)
        ].contains(&d.product_id())
            // Nova Elite base station exposes the OLED/info collections on interface 3, not 4
            // (interface 4 there is an unrelated consumer-control/media-key interface).
            && d.interface_number() == if d.product_id() == 0x2244 { 3 } else { 4 }
            })
            .collect();

        // We're expecting to find exactly two devices with different HID descriptors
        if device_infos.is_empty() {
            bail!("No matching devices connected");
        } else if device_infos.len() < 2 {
            bail!("Too few matching devices connected");
        } else if device_infos.len() > 2 {
            bail!("Too many matching devices connected");
        }

        // The HID report IDs differ by product; Nova Pro uses 6 for both the OLED and
        // info collections, but the Nova Elite base station declares report ID 1 for its
        // OLED collection (Col01) and report ID 7 for its info collection (Col02).
        let is_nova_elite = device_infos[0].product_id() == 0x2244;
        let oled_report_id: u8 = if is_nova_elite { 0x01 } else { 0x06 };
        let info_report_id: u8 = if is_nova_elite { 0x07 } else { 0x06 };

        // On Linux, both devices can get put under the same hidraw interface, meaning we use the same device for both
        let dev = if device_infos[0].path() == device_infos[1].path() {
            let Ok(dev) = device_infos[0].open_device(&api) else {
                bail!("Failed to connect to USB device");
            };
            DeviceMerge::Merged(dev)
        // On Windows (and maybe some Linux variants), they are separate interfaces and have to be opened separately
        } else {
            // Open both devices
            let Ok(mut devices) = device_infos
                .iter()
                .map(|info| anyhow::Ok(info.open_device(&api)?))
                .collect::<anyhow::Result<Vec<_>>>()
            else {
                bail!("Failed to connect to USB device");
            };

            // Get descriptors
            let Ok(mut device_reports) = devices
                .iter()
                .map(|dev| {
                    let mut buf = [0u8; MAX_REPORT_DESCRIPTOR_SIZE];
                    let sz = dev.get_report_descriptor(&mut buf)?;
                    anyhow::Ok(Vec::from(&buf[..sz]))
                })
                .collect::<anyhow::Result<Vec<_>>>()
            else {
                bail!("Failed to get USB device HID reports");
            };

            // Identify and open the two devices by their descriptors
            let Some(oled_dev_idx) = device_reports.iter().position(|desc| desc[1] == 0xc0) else {
                bail!("No OLED device found");
            };
            _ = device_reports.swap_remove(oled_dev_idx);
            let oled_dev = devices.swap_remove(oled_dev_idx);
            let Some(info_dev_idx) = device_reports.iter().position(|desc| desc[1] == 0x00) else {
                bail!("No info device found");
            };
            _ = device_reports.swap_remove(info_dev_idx);
            let info_dev = devices.swap_remove(info_dev_idx);

            DeviceMerge::Separate {
                oled: oled_dev,
                info: info_dev,
            }
        };

        Ok(Device {
            dev,
            model: DeviceModel::NovaPro,
            width: SCREEN_WIDTH,
            height: SCREEN_HEIGHT,
            oled_report_id,
            info_report_id,
        })
    }

    /// Dump the full device tree info for all SteelSeries devices to stdout for debug purposes
    pub fn dump_devices() {
        let Ok(api) = HidApi::new() else {
            eprintln!("Failed to initialize HID API.");
            return;
        };

        let device_infos: Vec<_> = api
            .device_list()
            .filter(|d| d.vendor_id() == 0x1038) // SteelSeries
            .collect();
        if device_infos.is_empty() {
            println!("No devices.");
            return;
        }

        println!("-----");
        for info in device_infos {
            println!("product={}", info.product_string().unwrap_or("?"));
            println!("pid={:#04x}", info.product_id());
            println!("interface={}", info.interface_number());
            println!("path={}", info.path().to_string_lossy());
            println!("usage={}", info.usage());
            println!("usage_page={:#06x}", info.usage_page());
            if let Ok(dev) = info.open_device(&api) {
                let mut buf = [0u8; MAX_REPORT_DESCRIPTOR_SIZE];
                if let Ok(sz) = dev.get_report_descriptor(&mut buf) {
                    println!("report desc sz={sz}, first 16 bytes: {:02x?}", &buf[0..16]);
                } else {
                    println!("getting report descriptor failed");
                }
            } else {
                println!("opening device failed");
            }
            println!("-----");
        }
    }

    /// Reconnect to a device.
    pub fn reconnect(&mut self) -> anyhow::Result<()> {
        *self = Self::connect()?;
        Ok(())
    }

    // Creates a HID feature report for a `ReportDrawable`
    // The Bitmap must already be within the report limits (from `prepare_for_report`)
    fn create_report(&self, d: &ReportDrawable) -> Vec<u8> {
        encode_report(self.model, self.oled_report_id, d)
    }

    // Splits up a `Bitmap` to be appropriately sized for being able to send over USB HID
    fn prepare_for_report<'a>(&self, bitmap: &'a Bitmap, x: isize, y: isize) -> Vec<ReportDrawable<'a>> {
        let mut w = bitmap.w;
        let mut h = bitmap.h;

        // Handle negative x/y by moving src_x/src_y
        let (x, src_x) = if x < 0 {
            w = w.saturating_sub((-x) as usize);
            (0, (-x) as usize)
        } else {
            (x as usize, 0)
        };
        let (y, src_y) = if y < 0 {
            h = h.saturating_sub((-y) as usize);
            (0, (-y) as usize)
        } else {
            (y as usize, 0)
        };

        // Crop size to screen
        let x = min(x, self.width);
        let y = min(y, self.height);
        if x + w >= self.width {
            w = self.width - x;
        }
        if y + h >= self.height {
            h = self.height - y;
        }

        // Split
        let mut vec = Vec::<ReportDrawable<'a>>::new();
        let splits = w.div_ceil(SCREEN_REPORT_SPLIT_SZ);
        for i in 0..splits {
            vec.push(ReportDrawable {
                bitmap,
                w: min(SCREEN_REPORT_SPLIT_SZ, w - i * SCREEN_REPORT_SPLIT_SZ),
                h,
                dst_x: x + (i * SCREEN_REPORT_SPLIT_SZ),
                dst_y: y,
                src_x: src_x + i * SCREEN_REPORT_SPLIT_SZ,
                src_y,
            });
        }
        vec
    }

    /// Draw a `Bitmap` at the given location.
    pub fn draw(&self, bitmap: &Bitmap, x: isize, y: isize) -> anyhow::Result<()> {
        let drawables = self.prepare_for_report(bitmap, x, y);
        for drawable in drawables {
            let report = self.create_report(&drawable);
            self.retry_report(&report)?;
        }
        Ok(())
    }

    fn retry_report(&self, data: &[u8]) -> anyhow::Result<()> {
        let mut i: u64 = 0;
        loop {
            match self.dev.oled().send_feature_report(data) {
                Ok(_) => return Ok(()),
                Err(err) => {
                    if i == 10 {
                        return Err(err.into());
                    }
                    i += 1;
                    spin_sleep::sleep(Duration::from_millis(i.pow(2)));
                }
            }
        }
    }

    /// Set screen brightness.
    pub fn set_brightness(&self, value: u8) -> anyhow::Result<()> {
        if value < 1 {
            bail!("brightness too low");
        } else if value > 0x0a {
            bail!("brightness too high");
        }
        let mut report = [0; 64];
        report[0] = self.oled_report_id; // hid report id
        report[1] = 0x85; // command id
        report[2] = value;
        self.dev.oled().write(&report)?;
        Ok(())
    }

    /// Probe device to fetch current state.
    /// Data is received via events.
    pub fn probe(&self) -> anyhow::Result<()> {
        let mut report = [0; 64];
        report[0] = self.info_report_id; // hid report id
        report[1] = 0xb0; // command id, get various data
        self.dev.info().write(&report)?;
        report[1] = 0x20; // command id, get volume info
        self.dev.info().write(&report)?;
        Ok(())
    }

    /// Return to SteelSeries UI.
    pub fn return_to_ui(&self) -> anyhow::Result<()> {
        let mut report = [0; 64];
        report[0] = self.oled_report_id; // hid report id
        report[1] = 0x95; // command id
        self.dev.oled().write(&report)?;
        Ok(())
    }

    // `buf[0]` is the HID report ID of the *incoming* report. On Nova Pro, unsolicited
    // push events (volume/connection/battery) come in tagged with report id 7, while
    // replies to commands we send come back tagged with the same id we sent (6). The
    // Nova Elite only declares a single input report id (`self.info_report_id`, 7) for
    // its info collection, so on that device command replies also come back as 7 -
    // hence matching against `self.info_report_id` rather than the literal `0x06`.
    fn parse_event(&self, buf: &[u8; 64]) -> Vec<DeviceEvent> {
        #[cfg(debug_assertions)]
        println!("parse_event: {:x?}", buf);
        match (buf[0], buf[1]) {
            // --- events ---

            // only contains new volume
            (0x07, 0x25) => vec![DeviceEvent::Volume {
                volume: 0x38u8.saturating_sub(buf[2]),
            }],

            // weird bytes values, but seem consistent
            (0x07, 0xb5) => vec![DeviceEvent::HeadsetConnection {
                wireless: buf[4] == 8,
                bluetooth: buf[3] == 1,
                bluetooth_on: buf[2] == 4,
            }],

            // 0-8 values for battery levels
            // we handle both event and command reply the same (because they look the same)
            // can fetch this info with a [0x06, 0xb7] command, but [0x06, 0xb0] seems superior (?)
            (0x07, 0xb7) => vec![DeviceEvent::Battery {
                headset: buf[2],
                // Omni reports charging state at byte 4 (byte 3 is the charging case battery)
                charging: if self.model == DeviceModel::NovaProOmni {
                    buf[4]
                } else {
                    buf[3]
                },
                // NOTE: there's a possibility `buf[4]` represents either the max value or simply just `8` for connected
            }],

            // --- command responses ---

            // version info, fetch with [<id>, 0x10]
            // basically useless for us so not implemented
            (id, 0x10) if id == self.info_report_id => vec![],

            // [<id>, 0x20] returns a bunch of info
            // same regardless of connected state
            // i think some of it is equalizer levels, but i've got no idea what the rest is
            (id, 0x20) if id == self.info_report_id => vec![DeviceEvent::Volume {
                volume: 0x38u8.saturating_sub(buf[3]), // NOTE: different byte from Volume event
            }],

            // unknown data, fetch with [<id>, 0x80]
            // same regardless of connected state
            // not implemented
            (id, 0x80) if id == self.info_report_id => vec![],

            // various data
            // there's a couple of bytes i've got no idea what they're supposed to represent
            (id, 0xb0) if id == self.info_report_id => vec![
                DeviceEvent::HeadsetConnection {
                    // Omni: wireless pairing state is at byte 14, charging state at byte 15
                    wireless: if self.model == DeviceModel::NovaProOmni {
                        buf[14] == 8
                    } else {
                        buf[15] == 8
                    },
                    bluetooth: buf[5] == 1,
                    bluetooth_on: buf[4] == 4,
                },
                DeviceEvent::Battery {
                    headset: buf[6],
                    charging: if self.model == DeviceModel::NovaProOmni {
                        buf[15]
                    } else {
                        buf[7]
                    },
                    // NOTE: `buf[15]` seems to behave the same as `buf[4]` in the event
                },
            ],

            // command reply variant of the 0xb7 battery event above
            (id, 0xb7) if id == self.info_report_id => vec![DeviceEvent::Battery {
                headset: buf[2],
                charging: buf[3],
            }],

            _ => vec![],
        }
    }

    /// Poll events from the device. This blocks until an event is returned.
    pub fn poll_event(&self) -> anyhow::Result<Vec<DeviceEvent>> {
        let mut buf = [0u8; 64];
        self.dev.info().set_blocking_mode(true)?;
        _ = self.dev.info().read(&mut buf)?;
        Ok(self.parse_event(&buf))
    }

    /// Return any pending events from the device. Non-blocking.
    pub fn get_events(&self) -> anyhow::Result<Vec<DeviceEvent>> {
        self.dev.info().set_blocking_mode(false)?;
        let mut events = vec![];
        loop {
            let mut buf = [0u8; 64];
            let len = self.dev.info().read(&mut buf)?;
            if len == 0 {
                break;
            } else {
                events.append(&mut self.parse_event(&buf));
            }
        }
        Ok(events)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Real 1036-byte draw_bitmap feature reports captured from SteelSeries GG
    // driving an Arctis Nova Pro Omni (USB capture attached to issue #33).
    const GG_LEFT: &[u8] = include_bytes!("../tests/fixtures/omni_gg_left.bin");
    const GG_RIGHT: &[u8] = include_bytes!("../tests/fixtures/omni_gg_right.bin");

    /// Decodes a captured Omni report into its header and pixels.
    fn decode(report: &[u8]) -> (usize, usize, usize, usize, Vec<bool>) {
        assert_eq!(report.len(), OMNI_REPORT_SIZE);
        assert_eq!(report[0], 0x01);
        assert_eq!(report[1], 0x93);
        let (x, y, w, h) = (
            report[2] as usize,
            report[3] as usize,
            report[4] as usize,
            report[5] as usize,
        );
        let mut pixels = Vec::with_capacity(w * h);
        for cx in 0..w {
            for cy in 0..h {
                let bit = cx * h + cy;
                pixels.push(report[6 + bit / 8] >> (bit % 8) & 1 == 1);
            }
        }
        (x, y, w, h, pixels)
    }

    #[test]
    fn omni_matches_captured_gg_reports() {
        for captured in [GG_LEFT, GG_RIGHT] {
            let (x, y, w, h, pixels) = decode(captured);
            assert_eq!((y, w, h), (OMNI_Y_OFFSET, 64, 56));
            // Build the content-space bitmap (128 x 52) this report draws from.
            let mut bitmap = Bitmap::new(SCREEN_WIDTH, OMNI_SCREEN_HEIGHT, false);
            for cx in 0..w {
                for cy in 0..OMNI_SCREEN_HEIGHT {
                    bitmap.data.set((x + cx) + cy * SCREEN_WIDTH, pixels[cx * h + cy]);
                }
            }
            let drawable = ReportDrawable {
                bitmap: &bitmap,
                w,
                h: OMNI_SCREEN_HEIGHT,
                dst_x: x,
                dst_y: 0,
                src_x: x,
                src_y: 0,
            };
            assert_eq!(encode_report(DeviceModel::NovaProOmni, 0x01, &drawable), captured);
        }
    }

    #[test]
    fn nova_pro_report_layout_unchanged() {
        let mut bitmap = Bitmap::new(64, 8, false);
        bitmap.data.set(0, true); // top-left pixel
        let drawable = ReportDrawable {
            bitmap: &bitmap,
            w: 64,
            h: 8,
            dst_x: 0,
            dst_y: 0,
            src_x: 0,
            src_y: 0,
        };
        let report = encode_report(DeviceModel::NovaPro, 0x06, &drawable);
        assert_eq!(report.len(), SCREEN_REPORT_SIZE);
        assert_eq!(&report[..6], &[0x06, 0x93, 0, 0, 64, 8]);
        assert_eq!(report[6], 0x01);
        assert!(report[7..].iter().all(|&b| b == 0));
    }
}
