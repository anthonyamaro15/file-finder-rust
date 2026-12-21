pub mod keymap;
pub mod settings;
pub mod theme;

pub use keymap::{Action, KeySequence, KeymapSettings};
pub use settings::{FinderSettings, LayoutStyle, NerdFontSetting, Settings, StatusBarStyle};
pub use theme::{Theme, ThemeColors};

use crate::errors::{AppError, AppResult};
use std::fs;
use std::path::{Path, PathBuf};

/// Initialize configuration directories and files on first run
pub fn ensure_config_directories() -> AppResult<()> {
    let config_dir = get_config_dir()?;
    let themes_dir = config_dir.join("themes");

    // Create the config dir if it doesn't exist
    if !config_dir.exists() {
        fs::create_dir_all(&config_dir).map_err(|e| AppError::Configuration {
            message: format!(
                "Failed to create config directory '{}': {}",
                config_dir.display(),
                e
            ),
        })?;
    }

    // Create <config dir>/themes if it doesn't exist
    if !themes_dir.exists() {
        fs::create_dir_all(&themes_dir).map_err(|e| AppError::Configuration {
            message: format!(
                "Failed to create themes directory '{}': {}",
                themes_dir.display(),
                e
            ),
        })?;
    }

    Ok(())
}

/// ff's own folder, for settings, themes, the folder index and the log:
/// `%APPDATA%\ff` on Windows, `~/.config/ff` on macOS and Linux.
pub fn get_config_dir() -> AppResult<PathBuf> {
    #[cfg(windows)]
    let base = dirs::config_dir().ok_or_else(|| AppError::Configuration {
        message: "Could not determine the AppData folder".to_string(),
    })?;
    #[cfg(not(windows))]
    let base = dirs::home_dir().ok_or_else(|| AppError::Configuration {
        message: "Could not determine home directory".to_string(),
    })?;

    Ok(config_dir_in(&base))
}

/// ff's folder in the roaming AppData folder `app_data`.
#[cfg(windows)]
pub(crate) fn config_dir_in(app_data: &Path) -> PathBuf {
    app_data.join("ff")
}

/// ff's folder under the home folder `home`.
#[cfg(not(windows))]
pub(crate) fn config_dir_in(home: &Path) -> PathBuf {
    home.join(".config").join("ff")
}

/// Get the themes directory path (`<config dir>/themes`)
pub fn get_themes_dir() -> AppResult<std::path::PathBuf> {
    Ok(get_config_dir()?.join("themes"))
}

/// Reset configuration by removing all config files and regenerating defaults
pub fn reset_configuration() -> AppResult<()> {
    let config_dir = get_config_dir()?;

    if config_dir.exists() {
        fs::remove_dir_all(&config_dir).map_err(|e| AppError::Configuration {
            message: format!(
                "Failed to remove config directory '{}': {}",
                config_dir.display(),
                e
            ),
        })?;
    }

    // Recreate directories and default files
    ensure_config_directories()?;
    Settings::create_default_if_missing()?;
    Theme::create_default_if_missing("onedark")?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn on_windows_ff_keeps_its_files_straight_in_app_data() {
        let app_data = Path::new(r"C:\Users\name\AppData\Roaming");
        assert_eq!(
            config_dir_in(app_data),
            PathBuf::from(r"C:\Users\name\AppData\Roaming\ff")
        );
    }

    #[cfg(windows)]
    #[test]
    fn on_windows_the_config_dir_is_ff_in_the_roaming_app_data_folder() {
        let dir = get_config_dir().unwrap();
        assert_eq!(dir.file_name().unwrap(), "ff");
        assert_eq!(dir.parent(), dirs::config_dir().as_deref());
        assert!(!dir.components().any(|part| part.as_os_str() == ".config"));
    }

    #[cfg(not(windows))]
    #[test]
    fn elsewhere_ff_keeps_its_files_in_dot_config_under_home() {
        assert_eq!(
            config_dir_in(Path::new("/home/name")),
            PathBuf::from("/home/name/.config/ff")
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn elsewhere_the_config_dir_is_still_dot_config_ff_under_home() {
        let home = dirs::home_dir().unwrap();
        assert_eq!(get_config_dir().unwrap(), home.join(".config").join("ff"));
    }
}
