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

/// Resolves `file` in the search order: the explicit folder if not empty, else `env` if not empty, the home
/// folder's `.local/share/uhd/images` if a home is known, then [`DEFAULT_DIRS`]. The first folder that holds
/// `file` wins.
///
/// # Errors
///
/// [`UsrpError::Image`] naming every path searched and the `images` setting if no folder holds `file`.
pub fn resolve_file(
    explicit: &str,
    env: Option<&str>,
    home: Option<&Path>,
    file: &str,
) -> Result<PathBuf, UsrpError> {
    let dirs = search_dirs(explicit, env, home);
    let mut searched = Vec::with_capacity(dirs.len());
    for dir in dirs {
        let path = dir.join(file);
        if path.is_file() {
            return Ok(path);
        }
        searched.push(path);
    }
    let searched = searched
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    Err(UsrpError::Image(format!(
        "{file} not found; searched {searched}; set the `images` setting (sdrkit: `--set images=<folder>`) to the folder that holds the USRP images"
    )))
}

/// The home folder of the user, from `HOME` or `USERPROFILE` if set.
fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

fn read_image(path: &Path, what: &str) -> Result<Vec<u8>, UsrpError> {
    std::fs::read(path).map_err(|_| UsrpError::image_missing(path, what))
}

/// Loads the firmware image, searching in the order of [`search_dirs`] for [`FIRMWARE_FILE`].
///
/// # Errors
///
/// [`UsrpError::Image`] naming the searched paths or the unreadable path and the `images` setting.
pub fn load_firmware(explicit: &str) -> Result<Vec<u8>, UsrpError> {
    let env = std::env::var(IMAGES_ENV).ok();
    load_firmware_in(explicit, env.as_deref(), home_dir().as_deref())
}

/// Loads the firmware image from the search folders `explicit`, `env` and `home`.
pub fn load_firmware_in(
    explicit: &str,
    env: Option<&str>,
    home: Option<&Path>,
) -> Result<Vec<u8>, UsrpError> {
    let path = resolve_file(explicit, env, home, FIRMWARE_FILE)?;
    read_image(&path, "firmware image")
}

/// Loads the bitstream of `product`, searching in the order of [`search_dirs`] for its file name.
///
/// # Errors
///
/// [`UsrpError::Image`] naming the searched paths or the unreadable path and the `images` setting.
pub fn load_bitstream(explicit: &str, product: Product) -> Result<Vec<u8>, UsrpError> {
    let env = std::env::var(IMAGES_ENV).ok();
    load_bitstream_in(explicit, env.as_deref(), home_dir().as_deref(), product)
}

/// Loads the bitstream of `product` from the search folders `explicit`, `env` and `home`.
pub fn load_bitstream_in(
    explicit: &str,
    env: Option<&str>,
    home: Option<&Path>,
    product: Product,
) -> Result<Vec<u8>, UsrpError> {
    let name = bitstream_file(product);
    let path = resolve_file(explicit, env, home, name)?;
    read_image(&path, &format!("bitstream {name}"))
}

/// Validates that the images of `product` can be resolved and read: its bitstream, plus the firmware when the
/// board needs it.
///
/// # Errors
///
/// [`UsrpError::Image`] naming the searched paths or the unreadable path and the `images` setting.
pub fn check_images(explicit: &str, product: Product, firmware: bool) -> Result<(), UsrpError> {
    let env = std::env::var(IMAGES_ENV).ok();
    check_images_in(explicit, env.as_deref(), home_dir().as_deref(), product, firmware)
}

/// Validates the images from the search folders `explicit`, `env` and `home`.
pub fn check_images_in(
    explicit: &str,
    env: Option<&str>,
    home: Option<&Path>,
    product: Product,
    firmware: bool,
) -> Result<(), UsrpError> {
    let mut files = vec![bitstream_file(product)];
    if firmware {
        files.push(FIRMWARE_FILE);
    }
    for file in files {
        let path = resolve_file(explicit, env, home, file)?;
        let what = if file == FIRMWARE_FILE {
            "firmware image".to_owned()
        } else {
            format!("bitstream {file}")
        };
        std::fs::File::open(&path).map_err(|_| UsrpError::image_missing(&path, &what))?;
    }
    Ok(())
}

/// The expected path of the firmware image in `dir`.
#[cfg(test)]
pub fn firmware_path(dir: &Path) -> PathBuf {
    dir.join(FIRMWARE_FILE)
}

/// The expected path of the bitstream of `product` in `dir`.
#[cfg(test)]
pub fn bitstream_path(dir: &Path, product: Product) -> PathBuf {
    dir.join(bitstream_file(product))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../tmp");
        let p = root.join(format!(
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
        let explicit_dir = temp_dir("explicit");
        let file = "usrp_b210_fpga.bin";
        let explicit_path = explicit_dir.join(file);
        std::fs::write(&explicit_path, b"fpga").unwrap();
        std::fs::write(env.join(file), b"env").unwrap();
        let home_images = home.join(".local/share/uhd/images");
        std::fs::create_dir_all(&home_images).unwrap();
        std::fs::write(home_images.join(file), b"home").unwrap();
        assert_eq!(
            resolve_file(
                explicit_dir.to_str().unwrap(),
                Some(env.to_str().unwrap()),
                Some(&home),
                file
            )
            .unwrap(),
            explicit_path
        );
        let _ = std::fs::remove_dir_all(&explicit_dir);
        let _ = std::fs::remove_dir_all(&env);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn the_environment_folder_is_the_fallback_then_the_home_folder_then_the_fixed_ones() {
        let env = temp_dir("env");
        let home = temp_dir("home");
        let home_images = home.join(".local/share/uhd/images");
        let _ = std::fs::create_dir_all(&home_images);
        let dirs = search_dirs("", Some(env.to_str().unwrap()), Some(&home));
        assert_eq!(dirs[0], env);
        assert_eq!(dirs[1], home_images);
        assert_eq!(
            &dirs[2..],
            &DEFAULT_DIRS
                .iter()
                .map(PathBuf::from)
                .collect::<Vec<_>>()[..]
        );
        // The environment folder wins when it holds the file.
        let file = "usrp_b210_fpga.bin";
        std::fs::write(env.join(file), b"env").unwrap();
        assert_eq!(
            resolve_file("", Some(env.to_str().unwrap()), Some(&home), file).unwrap(),
            env.join(file)
        );
        // An environment folder that does not exist falls back to the home folder.
        std::fs::write(home_images.join(file), b"home").unwrap();
        let missing = temp_dir("missing");
        let _ = std::fs::remove_dir_all(&missing);
        assert_eq!(
            resolve_file("", Some(missing.to_str().unwrap()), Some(&home), file).unwrap(),
            home_images.join(file)
        );
        let _ = std::fs::remove_dir_all(&env);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn an_existing_earlier_folder_missing_the_file_does_not_shadow_a_later_one() {
        let env = temp_dir("env-empty");
        let home = temp_dir("home-full");
        let home_images = home.join(".local/share/uhd/images");
        std::fs::create_dir_all(&home_images).unwrap();
        let file = bitstream_file(Product::B210);
        std::fs::write(home_images.join(file), b"fpga").unwrap();
        assert_eq!(
            resolve_file("", Some(env.to_str().unwrap()), Some(&home), file).unwrap(),
            home_images.join(file),
            "the existing empty environment folder does not shadow the file in the home folder"
        );
        let e = resolve_file(
            "",
            Some(env.to_str().unwrap()),
            Some(&home),
            "absent.bin",
        )
        .unwrap_err();
        let msg = e.to_string();
        assert!(msg.contains(&env.join("absent.bin").display().to_string()), "{msg}");
        assert!(
            msg.contains(&home_images.join("absent.bin").display().to_string()),
            "{msg}"
        );
        assert!(msg.contains("images"), "{msg}");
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
        let e = load_firmware_in(dir.to_str().unwrap(), None, None).unwrap_err();
        let msg = e.to_string();
        let expected = dir.join("usrp_b200_fw.hex");
        assert!(msg.contains(&expected.display().to_string()), "{msg}");
        assert!(msg.contains("usrp_b200_fw.hex"), "{msg}");
        assert!(msg.contains("images"), "{msg}");
        std::fs::write(expected, b"fw").unwrap();
        assert_eq!(
            load_firmware_in(dir.to_str().unwrap(), None, None).unwrap(),
            b"fw"
        );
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
            let e = load_bitstream_in(dir.to_str().unwrap(), None, None, product).unwrap_err();
            let msg = e.to_string();
            let expected = dir.join(name);
            assert!(msg.contains(&expected.display().to_string()), "{msg}");
            assert!(msg.contains(name), "{msg}");
            assert!(msg.contains("images"), "{msg}");
        }
        let name = bitstream_file(Product::B210);
        std::fs::write(dir.join(name), b"fpga").unwrap();
        assert_eq!(
            load_bitstream_in(dir.to_str().unwrap(), None, None, Product::B210).unwrap(),
            b"fpga"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
