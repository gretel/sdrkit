//! The firmware and bitstream images of the USRP boards: where they live and which file each board model needs.
//!
//! No images are bundled. The `images` setting names the folder; when it is empty the driver looks in `$UHD_IMAGES_DIR`
//! and then in the usual UHD image folders. The firmware is `usrp_b200_fw.hex`; the board's bitstream follows its model.

use crate::error::UsrpError;
use std::path::{Path, PathBuf};
use usrp_b2xx::Product;

/// The FX3 firmware image file name in the images folder.
pub const FIRMWARE_FILE: &str = "usrp_b200_fw.hex";

/// The fixed image folders searched when neither the `images` setting nor `UHD_IMAGES_DIR` names one, in order.
pub const DEFAULT_DIRS: [&str; 3] = [
    "/usr/local/share/uhd/images",
    "/opt/homebrew/share/uhd/images",
    "/usr/share/uhd/images",
];

/// The environment variable that names the images folder when the `images` setting is empty.
pub const IMAGES_ENV: &str = "UHD_IMAGES_DIR";

/// The bitstream file of `product`.
pub fn bitstream_file(product: Product) -> &'static str {
    match product {
        Product::B200 => "usrp_b200_fpga.bin",
        Product::B210 => "usrp_b210_fpga.bin",
        Product::B200Mini => "usrp_b200mini_fpga.bin",
        Product::B205Mini => "usrp_b205mini_fpga.bin",
        Product::B206Mini => "usrp_b206mini_fpga.bin",
    }
}

/// The folders to search for the images, in order: the explicit folder if not empty, else `env` if not empty, then
/// the home folder's `.local/share/uhd/images` if a home is known, then [`DEFAULT_DIRS`].
pub fn search_dirs(explicit: &str, env: Option<&str>, home: Option<&Path>) -> Vec<PathBuf> {
    let explicit = explicit.trim();
    if !explicit.is_empty() {
        return vec![PathBuf::from(explicit)];
    }
    let mut dirs = Vec::with_capacity(DEFAULT_DIRS.len() + 2);
    if let Some(env) = env.map(str::trim).filter(|s| !s.is_empty()) {
        dirs.push(PathBuf::from(env));
    }
    if let Some(home) = home {
        dirs.push(home.join(".local/share/uhd/images"));
    }
    for d in DEFAULT_DIRS {
        dirs.push(PathBuf::from(d));
    }
    dirs
}

/// Resolves the images folder: the explicit folder if not empty, else `env` if it names an existing folder, else the
/// first existing fixed folder in order; with none existing, the first folder of the search order.
pub fn resolve_dir(explicit: &str, env: Option<&str>, home: Option<&Path>) -> PathBuf {
    if !explicit.trim().is_empty() {
        return PathBuf::from(explicit.trim());
    }
    let dirs = search_dirs(explicit, env, home);
    dirs.iter()
        .find(|d| d.is_dir())
        .cloned()
        .unwrap_or_else(|| dirs[0].clone())
}

/// The home folder of the user, from `HOME` or `USERPROFILE` if set.
fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

/// Resolves the images folder from the process environment: the `images` setting, `UHD_IMAGES_DIR`, the home folder and
/// the fixed folders.
pub fn resolve(explicit: &str) -> PathBuf {
    let env = std::env::var(IMAGES_ENV).ok();
    resolve_dir(explicit, env.as_deref(), home_dir().as_deref())
}

/// The expected path of the firmware image in `dir`.
pub fn firmware_path(dir: &Path) -> PathBuf {
    dir.join(FIRMWARE_FILE)
}

/// The expected path of the bitstream of `product` in `dir`.
pub fn bitstream_path(dir: &Path, product: Product) -> PathBuf {
    dir.join(bitstream_file(product))
}

/// Reads the firmware image of `dir`.
///
/// # Errors
///
/// [`UsrpError::Image`] naming the expected path and the `images` setting if the file is missing or cannot be read.
pub fn read_firmware(dir: &Path) -> Result<Vec<u8>, UsrpError> {
    let path = firmware_path(dir);
    std::fs::read(&path).map_err(|_| UsrpError::image_missing(&path, "firmware image"))
}

/// Reads the bitstream of `product` from `dir`.
///
/// # Errors
///
/// [`UsrpError::Image`] naming the expected path and the `images` setting if the file is missing or cannot be read.
pub fn read_bitstream(dir: &Path, product: Product) -> Result<Vec<u8>, UsrpError> {
    let path = bitstream_path(dir, product);
    let name = bitstream_file(product);
    std::fs::read(&path)
        .map_err(|_| UsrpError::image_missing(&path, &format!("bitstream {name}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!(
            "sdrkit-usrp-images-{}-{tag}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn the_explicit_folder_wins_over_the_environment_and_home() {
        let env = temp_dir("env");
        let home = temp_dir("home");
        let _ = std::fs::create_dir_all(home.join(".local/share/uhd/images"));
        let explicit = "/explicit/uhd";
        let dirs = search_dirs(explicit, Some(env.to_str().unwrap()), Some(&home));
        assert_eq!(dirs, vec![PathBuf::from(explicit)]);
        assert_eq!(
            resolve_dir(explicit, Some(env.to_str().unwrap()), Some(&home)),
            PathBuf::from(explicit)
        );
        let _ = std::fs::remove_dir_all(&env);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn the_environment_folder_is_the_fallback_then_the_home_folder_then_the_fixed_ones() {
        let env = temp_dir("env");
        let home = temp_dir("home");
        let _ = std::fs::create_dir_all(home.join(".local/share/uhd/images"));
        let dirs = search_dirs("", Some(env.to_str().unwrap()), Some(&home));
        assert_eq!(dirs[0], env);
        assert_eq!(dirs[1], home.join(".local/share/uhd/images"));
        assert_eq!(
            &dirs[2..],
            &DEFAULT_DIRS
                .iter()
                .map(PathBuf::from)
                .collect::<Vec<_>>()[..]
        );
        // With the environment folder present it is resolved, not the home folder.
        assert_eq!(
            resolve_dir("", Some(env.to_str().unwrap()), Some(&home)),
            env
        );
        // An environment folder that does not exist falls back to an existing one.
        let missing = temp_dir("missing");
        let _ = std::fs::remove_dir_all(&missing);
        assert_eq!(
            resolve_dir("", Some(missing.to_str().unwrap()), Some(&home)),
            home.join(".local/share/uhd/images")
        );
        let _ = std::fs::remove_dir_all(&env);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn the_default_order_is_home_then_the_three_fixed_folders() {
        let home = Path::new("/home/u");
        let dirs = search_dirs("", None, Some(home));
        assert_eq!(
            dirs,
            vec![
                PathBuf::from("/home/u/.local/share/uhd/images"),
                PathBuf::from("/usr/local/share/uhd/images"),
                PathBuf::from("/opt/homebrew/share/uhd/images"),
                PathBuf::from("/usr/share/uhd/images"),
            ]
        );
        // Without a home only the fixed folders remain.
        assert_eq!(
            search_dirs("  ", Some(" "), None),
            DEFAULT_DIRS.iter().map(PathBuf::from).collect::<Vec<_>>()
        );
    }

    #[test]
    fn every_board_has_its_bitstream_file_name() {
        for (product, name) in [
            (Product::B200, "usrp_b200_fpga.bin"),
            (Product::B210, "usrp_b210_fpga.bin"),
            (Product::B200Mini, "usrp_b200mini_fpga.bin"),
            (Product::B205Mini, "usrp_b205mini_fpga.bin"),
            (Product::B206Mini, "usrp_b206mini_fpga.bin"),
        ] {
            assert_eq!(bitstream_file(product), name);
            assert_eq!(
                bitstream_path(Path::new("/img"), product),
                PathBuf::from("/img").join(name)
            );
        }
        assert_eq!(
            firmware_path(Path::new("/img")),
            PathBuf::from("/img/usrp_b200_fw.hex")
        );
    }

    #[test]
    fn a_missing_firmware_names_the_path_and_the_images_setting() {
        let dir = temp_dir("firmware");
        let e = read_firmware(&dir).unwrap_err();
        let msg = e.to_string();
        let expected = dir.join("usrp_b200_fw.hex");
        assert!(msg.contains(&expected.display().to_string()), "{msg}");
        assert!(msg.contains("usrp_b200_fw.hex"), "{msg}");
        assert!(msg.contains("images"), "{msg}");
        std::fs::write(expected, b"fw").unwrap();
        assert_eq!(read_firmware(&dir).unwrap(), b"fw");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_bitstream_names_the_path_the_board_file_and_the_images_setting() {
        let dir = temp_dir("bitstream");
        for (product, name) in [
            (Product::B200, "usrp_b200_fpga.bin"),
            (Product::B210, "usrp_b210_fpga.bin"),
            (Product::B200Mini, "usrp_b200mini_fpga.bin"),
            (Product::B205Mini, "usrp_b205mini_fpga.bin"),
            (Product::B206Mini, "usrp_b206mini_fpga.bin"),
        ] {
            let e = read_bitstream(&dir, product).unwrap_err();
            let msg = e.to_string();
            let expected = dir.join(name);
            assert!(msg.contains(&expected.display().to_string()), "{msg}");
            assert!(msg.contains(name), "{msg}");
            assert!(msg.contains("images"), "{msg}");
        }
        let name = bitstream_file(Product::B210);
        std::fs::write(dir.join(name), b"fpga").unwrap();
        assert_eq!(read_bitstream(&dir, Product::B210).unwrap(), b"fpga");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
