//! The errors of the USRP driver and the mapping of the vendored crate's errors to sdrkit's.

use sdrkit_core::NetError;
use sdrkit_driver_core::{DriverError, Unavailable};
use sdrkit_driver_usb::{UsbError, Unavailable as UsbUnavailable};

/// A failure of the USRP driver itself: the address, the images or the bootloader.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum UsrpError {
    /// No attached board matches the address.
    #[error("no USRP B2xx device matches the address")]
    NotFound,
    /// The serial number in the address matches more than one board.
    #[error("the serial number in the address matches {0} USRP devices")]
    Ambiguous(usize),
    /// An image file is missing or cannot be read. The text names the expected path and the `images` setting.
    #[error("{0}")]
    Image(String),
    /// Two channels in one direction with one in the other, a combination the hardware cannot run.
    #[error("unsupported channel combination: {rx} receive channel(s) with {tx} transmit channel(s) (valid are 1+0, 2+0, 0+1, 0+2, 1+1 and 2+2)")]
    Combination {
        /// Active receive channels.
        rx: usize,
        /// Active transmit channels.
        tx: usize,
    },
    /// A transmit request the driver refuses for another reason.
    #[error("{0}")]
    Tx(String),
}

impl UsrpError {
    /// The error for a missing image file at `path`, naming the file and the `images` setting.
    pub(crate) fn image_missing(path: &std::path::Path, what: &str) -> UsrpError {
        UsrpError::Image(format!(
            "{what} {}: not found; set the `images` setting (sdrkit: `--set images=<folder>`) to the folder that holds the USRP images",
            path.display()
        ))
    }

    /// The lasting reason a board cannot be used, if this error is one.
    pub fn unavailable(&self) -> Option<Unavailable> {
        match self {
            UsrpError::NotFound => Some(Unavailable::NotFound),
            _ => None,
        }
    }
}

impl From<UsrpError> for DriverError {
    fn from(e: UsrpError) -> DriverError {
        match e.unavailable() {
            Some(why) => DriverError::Unavailable { why },
            None => DriverError::driver(e),
        }
    }
}

/// The lasting reason of `u` in the driver's own terms, if it has one.
fn unavailable_error(u: UsbUnavailable) -> DriverError {
    Unavailable::error_of_key(u.key()).unwrap_or_else(|| DriverError::driver(UsrpError::NotFound))
}

/// Maps an error of the vendored crate to the driver error: an unplug is a closed link, a timeout a timed-out link,
/// a busy board is busy, a lasting USB reason is [`DriverError::Unavailable`], and anything else keeps its type.
pub fn device_error(e: usrp_b2xx::Error) -> DriverError {
    match &e {
        usrp_b2xx::Error::Usb(UsbError::Unplugged | UsbError::NoDevice) => {
            DriverError::Net(NetError::Closed)
        }
        usrp_b2xx::Error::Usb(UsbError::Timeout) | usrp_b2xx::Error::Timeout(_) => {
            DriverError::Net(NetError::TimedOut)
        }
        usrp_b2xx::Error::Usb(UsbError::Busy) | usrp_b2xx::Error::Busy(_) => DriverError::Busy,
        usrp_b2xx::Error::DeviceNotFound => DriverError::Unavailable {
            why: Unavailable::NotFound,
        },
        usrp_b2xx::Error::Usb(u) => match u.unavailable() {
            Some(why) => unavailable_error(why),
            None => DriverError::driver(e),
        },
        _ => DriverError::driver(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_usb_reasons_map_to_driver_errors() {
        let e = device_error(usrp_b2xx::Error::Usb(UsbError::Unplugged));
        assert_eq!(e, DriverError::Net(NetError::Closed));
        let e = device_error(usrp_b2xx::Error::Usb(UsbError::NoDevice));
        assert_eq!(e, DriverError::Net(NetError::Closed));
        let e = device_error(usrp_b2xx::Error::Usb(UsbError::Timeout));
        assert_eq!(e, DriverError::Net(NetError::TimedOut));
        let e = device_error(usrp_b2xx::Error::Timeout("x"));
        assert_eq!(e, DriverError::Net(NetError::TimedOut));
        let e = device_error(usrp_b2xx::Error::Busy("x"));
        assert_eq!(e, DriverError::Busy);
        let e = device_error(usrp_b2xx::Error::DeviceNotFound);
        assert!(matches!(
            e,
            DriverError::Unavailable {
                why: Unavailable::NotFound
            }
        ));
        let e = device_error(usrp_b2xx::Error::Usb(UsbError::NoPermission));
        assert!(matches!(
            e,
            DriverError::Unavailable {
                why: Unavailable::NoPermission
            }
        ));
        let e = device_error(usrp_b2xx::Error::Rfic("lock"));
        assert!(matches!(e, DriverError::Driver(_)));
        assert!(e.to_string().contains("lock"));
    }

    #[test]
    fn missing_images_name_the_path_and_setting() {
        let path = std::path::Path::new("/tmp/img/usrp_b200_fw.hex");
        let e = UsrpError::image_missing(path, "firmware image");
        let msg = e.to_string();
        assert!(msg.contains("/tmp/img/usrp_b200_fw.hex"), "{msg}");
        assert!(msg.contains("images"), "{msg}");
        let d = DriverError::from(UsrpError::NotFound);
        assert!(matches!(
            d,
            DriverError::Unavailable {
                why: Unavailable::NotFound
            }
        ));
        let a = DriverError::from(UsrpError::Ambiguous(2));
        assert!(matches!(a, DriverError::Driver(_)));
        assert!(a.to_string().contains("2 USRP devices"));
    }
}
