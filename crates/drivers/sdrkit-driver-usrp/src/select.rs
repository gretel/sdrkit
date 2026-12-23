//! The address of a USRP B2xx board and the devices it selects: empty (the first board or bootloader), a serial
//! number, `#<n>` (the n-th of the bus listing, from 0) or `@<bus>-<port path>`.
//!
//! A bare Cypress FX3 bootloader (`0x04b4:0x00f0` or `0x04b4:0x00f3`) is listed too: the driver uploads the firmware
//! to it when it opens.

use crate::error::UsrpError;
use sdrkit_driver_core::DriverError;
use sdrkit_driver_usb::UsbDeviceInfo;
use usrp_b2xx::transport::{
    is_b2xx, is_fx3_bootloader, VID_CYPRESS, VID_ETTUS, VID_NI,
};

/// Which board an address selects.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Selector {
    /// The first board or FX3 bootloader on the bus.
    First,
    /// The board whose serial number is this (case-insensitive, exact).
    Serial(String),
    /// The n-th board or bootloader of the bus listing, from 0.
    Index(usize),
    /// The device at this bus position (`<bus>-<port>.<port>..`).
    Path(String),
}

impl Selector {
    /// Reads `address`, with or without the schemes `usb:` and `usrp:` and an optional `//`.
    ///
    /// # Errors
    ///
    /// [`DriverError::Address`] for a text that is none of the forms.
    pub fn parse(address: &str) -> Result<Selector, DriverError> {
        let mut a = address.trim();
        for scheme in ["usb:", "usrp:"] {
            if let Some(rest) = a.strip_prefix(scheme) {
                a = rest.strip_prefix("//").unwrap_or(rest);
            }
        }
        if a.is_empty() {
            return Ok(Selector::First);
        }
        if let Some(n) = a.strip_prefix('#') {
            return n
                .parse()
                .map(Selector::Index)
                .map_err(|_| DriverError::Address);
        }
        if let Some(p) = a.strip_prefix('@') {
            return if p.contains('-') && !p.contains(char::is_whitespace) {
                Ok(Selector::Path(p.to_string()))
            } else {
                Err(DriverError::Address)
            };
        }
        if a.len() <= 32 && a.chars().all(|c| c.is_ascii_alphanumeric()) {
            return Ok(Selector::Serial(a.to_ascii_lowercase()));
        }
        Err(DriverError::Address)
    }

    /// The address text of the selector, with the scheme `usrp:`.
    pub fn address(&self) -> String {
        match self {
            Selector::First => "usrp:".into(),
            Selector::Serial(s) => format!("usrp:{s}"),
            Selector::Index(n) => format!("usrp:#{n}"),
            Selector::Path(p) => format!("usrp:@{p}"),
        }
    }

    /// The selector that finds `info` again after a re-plug: its serial number, else its bus position.
    pub fn pinned(info: &UsbDeviceInfo) -> Selector {
        match info.serial.as_deref().filter(|s| !s.is_empty()) {
            Some(s) => Selector::Serial(s.to_ascii_lowercase()),
            None => Selector::Path(info.path()),
        }
    }
}

/// True for a board whose identity is programmed: Ettus `0x2500:0x0020..0x0023` and NI `0x3923:0x7813/0x7814`.
pub fn is_usrp(vendor_id: u16, product_id: u16) -> bool {
    (vendor_id == VID_ETTUS || vendor_id == VID_NI) && is_b2xx(vendor_id, product_id)
}

/// True for a bare Cypress FX3 bootloader (`0x04b4:0x00f0` or `0x04b4:0x00f3`), which needs the firmware upload.
pub fn is_bootloader(vendor_id: u16, product_id: u16) -> bool {
    vendor_id == VID_CYPRESS && is_fx3_bootloader(vendor_id, product_id)
}

/// The boards and bootloaders of `list` in bus order.
fn candidates(list: &[UsbDeviceInfo]) -> Vec<&UsbDeviceInfo> {
    list.iter()
        .filter(|d| is_usrp(d.vendor_id, d.product_id) || is_bootloader(d.vendor_id, d.product_id))
        .collect()
}

/// The device of `list` that `sel` selects.
///
/// `First` takes the first board or bootloader; `Index` the n-th of them from 0; `Serial` a board whose serial number
/// is exactly the given one (case-insensitive); `Path` the device at that bus position. A bootloader has no serial
/// and is not selected by serial.
///
/// # Errors
///
/// [`UsrpError::NotFound`] if none matches, [`UsrpError::Ambiguous`] for a serial number that matches several boards.
pub fn find(list: &[UsbDeviceInfo], sel: &Selector) -> Result<UsbDeviceInfo, UsrpError> {
    let all = candidates(list);
    let found = match sel {
        Selector::First => all.first().map(|d| (*d).clone()),
        Selector::Index(n) => all.get(*n).map(|d| (*d).clone()),
        Selector::Path(p) => all
            .iter()
            .find(|d| d.path() == *p)
            .map(|d| (*d).clone()),
        Selector::Serial(s) => {
            let m: Vec<&UsbDeviceInfo> = all
                .iter()
                .copied()
                .filter(|d| {
                    d.serial
                        .as_deref()
                        .is_some_and(|x| x.eq_ignore_ascii_case(s))
                })
                .collect();
            match m.as_slice() {
                [] => None,
                [d] => Some((*d).clone()),
                many => return Err(UsrpError::Ambiguous(many.len())),
            }
        }
    };
    found.ok_or(UsrpError::NotFound)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sdrkit_driver_usb::UsbId;

    fn dev(id: u64, vid: u16, pid: u16, serial: Option<&str>, ports: &[u8]) -> UsbDeviceInfo {
        let mut d = UsbDeviceInfo::new(UsbId(id), vid, pid);
        d.serial = serial.map(str::to_owned);
        d.bus = "1".into();
        d.ports = ports.to_vec();
        d.manufacturer = Some("Ettus Research LLC".into());
        d
    }

    #[test]
    fn addresses_parse_in_every_form() {
        assert_eq!(Selector::parse(""), Ok(Selector::First));
        assert_eq!(Selector::parse("usrp:"), Ok(Selector::First));
        assert_eq!(Selector::parse("usb:usrp:"), Ok(Selector::First));
        assert_eq!(Selector::parse("usb://usrp://"), Ok(Selector::First));
        assert_eq!(Selector::parse("usrp:#1"), Ok(Selector::Index(1)));
        assert_eq!(Selector::parse("@2-1.4"), Ok(Selector::Path("2-1.4".into())));
        assert_eq!(
            Selector::parse("usrp:BADC10E"),
            Ok(Selector::Serial("badc10e".into()))
        );
        assert_eq!(
            Selector::parse("usb:usrp:BADC10E"),
            Ok(Selector::Serial("badc10e".into()))
        );
        assert_eq!(
            Selector::parse("usb://usrp://BADC10E"),
            Ok(Selector::Serial("badc10e".into()))
        );
        assert_eq!(Selector::parse("#x"), Err(DriverError::Address));
        assert_eq!(Selector::parse("@noseparator"), Err(DriverError::Address));
        assert_eq!(Selector::parse("not a serial"), Err(DriverError::Address));
        assert_eq!(Selector::parse("usrp:not a serial"), Err(DriverError::Address));
        assert_eq!(Selector::Index(2).address(), "usrp:#2");
        assert_eq!(Selector::First.address(), "usrp:");
        assert_eq!(
            Selector::Serial("badc10e".into()).address(),
            "usrp:badc10e"
        );
        assert_eq!(Selector::Path("1-2".into()).address(), "usrp:@1-2");
    }

    #[test]
    fn ids_match_the_b2xx_boards_and_bootloader() {
        for (vid, pid) in [
            (0x2500, 0x0020),
            (0x2500, 0x0021),
            (0x2500, 0x0022),
            (0x2500, 0x0023),
            (0x3923, 0x7813),
            (0x3923, 0x7814),
        ] {
            let d = dev(1, vid, pid, None, &[1]);
            let _ = &d;
            assert!(is_usrp(vid, pid), "{vid:04x}:{pid:04x}");
            assert!(!is_bootloader(vid, pid));
        }
        for pid in [0x00f0, 0x00f3] {
            let d = dev(1, 0x04b4, pid, None, &[1]);
            let _ = &d;
            assert!(is_bootloader(0x04b4, pid), "{pid:04x}");
            assert!(!is_usrp(0x04b4, pid));
        }
        assert!(!is_usrp(0x1d50, 0x6089));
        assert!(!is_bootloader(0x1d50, 0x6089));
    }

    #[test]
    fn selectors_find_their_devices() {
        let list = vec![
            dev(9, 0x0bda, 0x2838, None, &[1]),
            dev(1, 0x3923, 0x7814, Some("BADC10E"), &[2]),
            dev(2, 0x2500, 0x0020, Some("30AB123"), &[3, 1]),
            dev(3, 0x04b4, 0x00f3, None, &[4]),
        ];
        let id = |sel: &Selector| find(&list, sel).map(|d| d.id.0);
        // First is the first board or bootloader, not the unrelated dongle.
        assert_eq!(id(&Selector::First), Ok(1));
        assert_eq!(id(&Selector::Index(0)), Ok(1));
        assert_eq!(id(&Selector::Index(1)), Ok(2));
        assert_eq!(id(&Selector::Index(2)), Ok(3));
        assert_eq!(id(&Selector::Index(3)), Err(UsrpError::NotFound));
        assert_eq!(id(&Selector::Path("1-3.1".into())), Ok(2));
        assert_eq!(id(&Selector::Path("1-4".into())), Ok(3));
        // Serial matches exactly, case-insensitively.
        assert_eq!(id(&Selector::Serial("badc10e".into())), Ok(1));
        assert_eq!(id(&Selector::Serial("BADC10E".into())), Ok(1));
        assert_eq!(id(&Selector::Serial("BADC".into())), Err(UsrpError::NotFound));
        assert_eq!(id(&Selector::Serial("badc10e0".into())), Err(UsrpError::NotFound));
        let both = vec![list[1].clone(), list[1].clone()];
        assert_eq!(
            find(&both, &Selector::Serial("badc10e".into())).err(),
            Some(UsrpError::Ambiguous(2))
        );
        let none = vec![list[0].clone()];
        assert_eq!(find(&none, &Selector::First).err(), Some(UsrpError::NotFound));
    }

    #[test]
    fn a_bootloader_alone_is_found_by_first_and_index() {
        let list = vec![dev(7, 0x04b4, 0x00f0, None, &[2])];
        assert_eq!(find(&list, &Selector::First).unwrap().id, UsbId(7));
        assert_eq!(find(&list, &Selector::Index(0)).unwrap().id, UsbId(7));
        assert_eq!(
            find(&list, &Selector::Serial("BADC10E".into())).err(),
            Some(UsrpError::NotFound)
        );
    }

    #[test]
    fn pinned_prefers_the_serial_then_the_bus_position() {
        let d = dev(1, 0x3923, 0x7814, Some("BADC10E"), &[2, 1]);
        assert_eq!(
            Selector::pinned(&d),
            Selector::Serial("badc10e".into())
        );
        let mut d = dev(1, 0x04b4, 0x00f3, None, &[2, 1]);
        assert_eq!(Selector::pinned(&d), Selector::Path("1-2.1".into()));
        d.serial = Some(String::new());
        assert_eq!(Selector::pinned(&d), Selector::Path("1-2.1".into()));
    }
}
