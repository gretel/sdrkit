//! The driver as the host sees it on a scripted USB bus: the descriptor, the address forms and the selection errors.

use sdrkit_core::{Value, Values};
use sdrkit_driver_core::{DriverError, Opens, SourceDriver};
use sdrkit_driver_usrp::{is_bootloader, is_usrp, Selector, UsrpDriver};
use sdrkit_driver_usb::{FakeUsb, Script, UsbBus, UsbDeviceInfo};
use sdrkit_graph::stream::SampleType;
use std::sync::Arc;

fn values(driver: &UsrpDriver) -> Values {
    let schema = driver.descriptor().decl().schema().clone();
    Values::defaults(&schema)
}

fn driver(text: &str) -> UsrpDriver {
    UsrpDriver::new(Arc::new(FakeUsb::from_text(text).unwrap()) as Arc<dyn UsbBus>)
}

const B210: &str = "sdrkit-usb 1\nmode strict\ndevice 1 3923:7814 bus=\"1\" ports=1 manufacturer=\"Ettus Research LLC\" product=\"USRP B210\" serial=\"BADC10E\" speed=super\n";

#[test]
fn the_descriptor_names_the_kind_its_addresses_settings_streams_and_readings() {
    let d = driver(B210);
    let desc = d.descriptor();
    assert_eq!(desc.key, "usrp");
    assert_eq!(desc.opens, Opens::Once);
    for form in [
        "usrp:",
        "usrp:<serial>",
        "usrp:#<n>",
        "usrp:@<bus>-<port path>",
        "usb:usrp:",
    ] {
        assert!(
            desc.addresses.iter().any(|a| a.starts_with(form)),
            "missing address form {form}: {:?}",
            desc.addresses
        );
    }
    let decl = desc.decl();
    let schema = decl.schema();
    for key in [
        "centre_hz",
        "gain",
        "agc",
        "rate",
        "bandwidth",
        "rate_exact",
        "bias_tee",
        "images",
        "receivers",
        "antenna",
        "gainmode",
        "gain2",
        "gainmode2",
        "dc_removal",
    ] {
        assert!(schema.id(key).is_ok(), "missing setting {key}");
    }
    assert_eq!(desc.produces[0].sample, SampleType::Cs16);
    assert_eq!(desc.accepts[0].sample, SampleType::Cf32);
    let readings: Vec<&str> = desc.readings.iter().map(|f| f.key()).collect();
    for key in [
        "product",
        "revision",
        "serial",
        "fpga",
        "firmware",
        "usb_speed",
        "lo_locked",
        "rx_alignment",
        "device_overflows",
        "lost_packets",
        "queue_drops",
    ] {
        assert!(readings.contains(&key), "missing reading {key}: {readings:?}");
    }
}

#[test]
fn selectors_parse_render_and_pin() {
    assert_eq!(Selector::parse("usrp:").unwrap(), Selector::First);
    assert_eq!(Selector::parse("usb:usrp:").unwrap().address(), "usrp:");
    let sel = Selector::parse("usb:usrp:BADC10E").unwrap();
    assert_eq!(sel, Selector::Serial("badc10e".into()));
    assert_eq!(sel.address(), "usrp:badc10e");
    assert_eq!(
        Selector::parse("usrp:#3").unwrap().address(),
        "usrp:#3"
    );
    assert_eq!(
        Selector::parse("usrp:@1-2.1").unwrap().address(),
        "usrp:@1-2.1"
    );
    assert!(Selector::parse("usrp:not a serial").is_err());
    let mut info = UsbDeviceInfo::new(
        sdrkit_driver_usb::UsbId(1),
        0x3923,
        0x7814,
    );
    info.bus = "2".into();
    info.ports = vec![1, 4];
    info.serial = Some("BADC10E".into());
    assert_eq!(
        Selector::pinned(&info),
        Selector::Serial("badc10e".into())
    );
    info.serial = None;
    assert_eq!(Selector::pinned(&info), Selector::Path("2-1.4".into()));
    assert!(is_usrp(0x2500, 0x0020));
    assert!(is_usrp(0x3923, 0x7814));
    assert!(is_bootloader(0x04b4, 0x00f0));
    assert!(!is_usrp(0x04b4, 0x00f3));
}

#[test]
fn an_absent_board_is_not_found_and_a_bad_address_is_an_address_error() {
    let d = driver("sdrkit-usb 1\nmode strict\ndevice 1 0bda:2838 bus=\"1\" ports=1\n");
    let v = values(&d);
    let e = d.open("usrp:", &v).err().unwrap();
    assert!(
        matches!(
            e,
            DriverError::Unavailable {
                why: sdrkit_driver_core::Unavailable::NotFound
            }
        ),
        "{e:?}"
    );
    let d = driver(B210);
    let v = values(&d);
    assert_eq!(d.open("bad address", &v).err(), Some(DriverError::Address));
    let e = d.open("usrp:NOPE", &v).err().unwrap();
    assert!(
        matches!(
            e,
            DriverError::Unavailable {
                why: sdrkit_driver_core::Unavailable::NotFound
            }
        ),
        "{e:?}"
    );
    assert!(d.open("usrp:#4", &v).is_err());
}

#[test]
fn a_serial_matching_two_boards_is_ambiguous() {
    let text = "sdrkit-usb 1\nmode strict\n\
        device 1 3923:7814 bus=\"1\" ports=1 serial=\"BADC10E\"\n\
        device 2 3923:7814 bus=\"1\" ports=2 serial=\"BADC10E\"\n";
    let d = driver(text);
    let v = values(&d);
    let e = d.open("usrp:BADC10E", &v).err().unwrap();
    let msg = e.to_string();
    assert!(msg.contains("2 USRP devices"), "{msg}");
}

#[test]
fn settings_at_checks_the_address_shape() {
    let d = driver(B210);
    assert!(d.settings_at("usrp:").unwrap().is_empty());
    assert!(d.settings_at("usrp:#2").unwrap().is_empty());
    assert!(d.settings_at("usrp:@1-2").unwrap().is_empty());
    assert_eq!(d.settings_at("bad address").err(), Some(DriverError::Address));
}

#[test]
fn a_bootloader_asks_for_the_firmware_image_in_the_images_folder() {
    let d = driver("sdrkit-usb 1\nmode strict\ndevice 1 04b4:00f3 bus=\"1\" ports=1\n");
    let schema = d.descriptor().decl().schema().clone();
    let mut v = Values::defaults(&schema);
    let id = schema.id("images").unwrap();
    let dir = "/tmp/sdrkit-usrp-no-images";
    v.set(id, &Value::Text(dir.into())).unwrap();
    let e = d.open("usrp:", &v).err().unwrap();
    let msg = e.to_string();
    assert!(msg.contains(dir), "{msg}");
    assert!(msg.contains("usrp_b200_fw.hex"), "{msg}");
    assert!(msg.contains("images"), "{msg}");
}

#[test]
fn the_bus_vector_script_attaches_a_b210() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/vectors/usb/usrp/b210-bus.txt");
    let script = Script::load(&path).unwrap();
    let bus = FakeUsb::new(script);
    let devices = bus.devices().unwrap();
    assert_eq!(devices.len(), 1);
    let d = &devices[0];
    assert_eq!((d.vendor_id, d.product_id), (0x3923, 0x7814));
    assert_eq!(d.serial.as_deref(), Some("BADC10E"));
    assert!(is_usrp(d.vendor_id, d.product_id));
    assert_eq!(Selector::pinned(d).address(), "usrp:badc10e");
}
